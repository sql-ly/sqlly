//! What the database itself keeps from this login: columns it answers with a
//! stand-in, and rows it leaves out. A recorded stand-in would later be
//! restored as if it were the real value.

use serde::{Deserialize, Serialize};
use sqlly_core::{ConnectionKind, DatabaseType, SqlParam};

use super::catalog::{flag, number, string, table_sql};
use super::session::{ChangeSession, are_on, key_checks_sql};
use super::{ChangeResult, refuse};
use crate::datacompare::proof::{
    catalog::{MYSQL_GRANTS, MYSQL_REVOKES, MYSQL_VERSION, hidden_sql, sight_sql},
    types::Dialect,
};

/// Whether a row policy can leave out rows of a table for this login.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RowPolicy {
    #[default]
    None,
    Active,
    /// This login may not see the policies.
    Unknown,
}

/// Refuses a table with a column this login gets no real values from.
pub(super) async fn check_masks(
    session: &mut dyn ChangeSession,
    schema: &str,
    table: &str,
) -> ChangeResult<()> {
    let db = session.database_type();
    let mut masked = match db.connection_kind() {
        ConnectionKind::Tds => tds_masked(session, schema, table).await?,
        ConnectionKind::PostgresWire if db != DatabaseType::CockroachDb => {
            pg_masked(session, schema, table).await?
        }
        _ => Vec::new(),
    };
    if masked.is_empty() {
        return Ok(());
    }
    masked.sort();
    masked.dedup();
    let columns = masked.join(", ");
    Err(refuse(
        "services.data_change.errors.masked_by_server",
        format!(
            "The database hides the real values of {columns} from this login, so SQLLY could neither show nor restore them. Use a login that can see them"
        ),
    )
    .with_arg("columns", columns))
}

/// The answers of [`hidden_sql`] for one table.
async fn found(
    session: &mut dyn ChangeSession,
    dialect: Dialect,
    what: &str,
    schema: &str,
    table: &str,
) -> ChangeResult<Vec<String>> {
    let mut found = Vec::new();
    for sql in hidden_sql(dialect, &[schema.to_string()]) {
        for row in session.query(&sql, &[]).await? {
            if string(&row, 0) == what && string(&row, 1) == schema && string(&row, 2) == table {
                found.push(string(&row, 3));
            }
        }
    }
    Ok(found)
}

/// How many of `names` the server's own catalog has. An unknown one would end
/// the transaction.
async fn tds_catalog(session: &mut dyn ChangeSession, names: &str) -> ChangeResult<Option<u64>> {
    let sql = format!(
        "SELECT CONVERT(bigint, COUNT(*)) FROM sys.all_objects \
         WHERE schema_id = SCHEMA_ID('sys') AND name IN ({names})"
    );
    let rows = session.query(&sql, &[]).await?;
    Ok(number(rows.first().and_then(|r| r.first())))
}

const TDS_VIEWS: &str = "'masked_columns', 'security_predicates', 'security_policies'";

/// Dynamic data masking and Always Encrypted.
async fn tds_masked(
    session: &mut dyn ChangeSession,
    schema: &str,
    table: &str,
) -> ChangeResult<Vec<String>> {
    // The catalog columns arrived with SQL Server 2016.
    let known = session
        .query(
            "SELECT CONVERT(bigint, COUNT(*)) FROM sys.all_columns \
             WHERE object_id = OBJECT_ID('sys.columns') AND name IN ('is_masked', 'encryption_type')",
            &[],
        )
        .await?;
    // Without a clear answer the columns are asked for, which an older server
    // refuses.
    if number(known.first().and_then(|r| r.first())).is_some_and(|n| n < 2) {
        return Ok(Vec::new());
    }
    // Which masks this login sees through is the shared query's to say. If the
    // server cannot answer it, every mask counts, as does a column whose state
    // is not known.
    let shared = tds_catalog(session, TDS_VIEWS).await? == Some(3);
    let hides = if shared {
        "c.is_masked IS NULL"
    } else {
        "COALESCE(c.is_masked, 1) = 1"
    };
    let sql = format!(
        "SELECT c.name FROM sys.columns c WHERE c.object_id = OBJECT_ID(@P1) \
         AND (c.encryption_type IS NOT NULL OR {hides})"
    );
    let name = SqlParam::String(table_sql(session.database_type(), schema, table));
    let rows = session.query(&sql, &[name]).await?;
    let mut masked: Vec<String> = rows.iter().map(|row| string(row, 0)).collect();
    if shared {
        masked.extend(found(session, Dialect::SqlServer, "mask", schema, table).await?);
    }
    Ok(masked)
}

/// PostgreSQL has no masks of its own. The Anonymizer extension labels the
/// roles it masks, and can then alter columns without a label as well.
async fn pg_masked(
    session: &mut dyn ChangeSession,
    schema: &str,
    table: &str,
) -> ChangeResult<Vec<String>> {
    let role = session
        .query(
            "SELECT CASE WHEN EXISTS (SELECT 1 FROM pg_catalog.pg_shseclabel l \
             JOIN pg_catalog.pg_roles r ON r.oid = l.objoid \
             WHERE l.classoid = 'pg_catalog.pg_authid'::regclass AND l.label ~* '^\\s*MASKED' \
             AND (r.rolname = current_user OR pg_has_role(current_user, r.oid, 'MEMBER'))) \
             THEN 1::int8 ELSE 0::int8 END",
            &[],
        )
        .await?;
    if number(role.first().and_then(|r| r.first())) == Some(0) {
        return Ok(Vec::new());
    }
    let name = SqlParam::String(table_sql(session.database_type(), schema, table));
    let rows = session
        .query(
            "SELECT a.attname::text FROM pg_catalog.pg_attribute a \
             WHERE a.attrelid = to_regclass($1::text) AND a.attnum > 0 AND NOT a.attisdropped",
            &[name],
        )
        .await?;
    Ok(rows.iter().map(|row| string(row, 0)).collect())
}

/// Whether SQL Server lists everything to this login that acts on the table,
/// also from other schemas. Anything but a clear yes counts as no.
pub(super) async fn sees_definitions(
    session: &mut dyn ChangeSession,
    schema: &str,
) -> ChangeResult<bool> {
    let Some(sql) = sight_sql(Dialect::SqlServer, &[schema.to_string()], false) else {
        return Ok(false);
    };
    let rows = session.query(&sql, &[]).await?;
    Ok(rows.first().is_some_and(|row| flag(row, 1)))
}

/// Refuses a session that does not check foreign keys although SQLLY switched
/// that on: a delete would leave rows elsewhere that refer to nothing.
pub(super) async fn check_key_checks(session: &mut dyn ChangeSession) -> ChangeResult<()> {
    let Some(sql) = key_checks_sql(session.database_type()) else {
        return Ok(());
    };
    if are_on(&session.query(sql, &[]).await?) {
        return Ok(());
    }
    Err(refuse(
        "services.data_change.errors.key_checks_off",
        "SQLLY could not switch on foreign key checks for this connection. Without them, a change could leave rows in other tables that refer to nothing",
    ))
}

/// Whether a foreign key this login is not shown may refer to the table. SQL
/// Server counts the hidden ones too when it says that there is none.
pub(super) async fn tds_hides_foreign_keys(
    session: &mut dyn ChangeSession,
    schema: &str,
    table: &str,
) -> ChangeResult<bool> {
    if sees_definitions(session, schema).await? {
        return Ok(false);
    }
    let name = SqlParam::String(table_sql(session.database_type(), schema, table));
    let rows = session
        .query(
            "SELECT CONVERT(bigint, OBJECTPROPERTY(OBJECT_ID(@P1), 'TableHasForeignRef'))",
            &[name],
        )
        .await?;
    Ok(number(rows.first().and_then(|r| r.first())) != Some(0))
}

/// Whether MySQL can take rights back in part, if that can be known. It then
/// also reads `%` and `_` in the database of a grant as they stand.
pub(super) async fn partial_revokes(session: &mut dyn ChangeSession) -> Option<bool> {
    match session.query(MYSQL_REVOKES, &[]).await {
        Ok(rows) => match number(rows.first().and_then(|r| r.first())) {
            Some(0) => Some(false),
            Some(1) => Some(true),
            _ => None,
        },
        // Only MySQL 8 can do it.
        Err(_) => {
            let version = session.query(MYSQL_VERSION, &[]).await.unwrap_or_default();
            let version = version.first().map(|r| string(r, 0)).unwrap_or_default();
            (version.contains("MariaDB") || version.starts_with("5.")).then_some(false)
        }
    }
}

/// What MySQL took back from rights to the whole server, which
/// `information_schema` does not show: the rights and the database of each.
/// `None` if that cannot be known.
pub(super) async fn mysql_revokes(session: &mut dyn ChangeSession) -> Option<Vec<Revoke>> {
    if partial_revokes(session).await == Some(false) {
        return Some(Vec::new());
    }
    let rows = session.query(MYSQL_GRANTS, &[]).await.ok()?;
    if rows.is_empty() {
        return None;
    }
    let lines = rows.iter().map(|row| string(row, 0));
    lines
        .filter_map(|line| line.strip_prefix("REVOKE ").map(Revoke::read))
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Revoke {
    rights: String,
    database: String,
}

impl Revoke {
    /// ``SELECT, INSERT ON `database`.* FROM …``
    fn read(line: &str) -> Option<Self> {
        let (rights, rest) = line.split_once(" ON `")?;
        let (database, _) = rest.split_once("`.* FROM ")?;
        Some(Self {
            rights: rights.to_string(),
            database: database.replace("``", "`"),
        })
    }

    fn takes(&self, right: &str) -> bool {
        self.rights
            .split(", ")
            .any(|r| r == right || r.starts_with("ALL"))
    }

    pub(super) fn hides_triggers_of(&self, schema: &str) -> bool {
        self.takes("TRIGGER") && self.database.to_lowercase() == schema.to_lowercase()
    }

    /// A table that refers to another can be in any database but the server's
    /// own.
    pub(super) fn hides_foreign_keys(&self) -> bool {
        self.takes("SELECT")
            && !["mysql", "sys", "performance_schema", "information_schema"]
                .contains(&self.database.as_str())
    }
}

pub(super) async fn row_policy(
    session: &mut dyn ChangeSession,
    schema: &str,
    table: &str,
) -> ChangeResult<RowPolicy> {
    let dialect = match session.database_type().connection_kind() {
        ConnectionKind::Tds => {
            // None of the three before SQL Server 2016.
            match tds_catalog(session, TDS_VIEWS).await? {
                Some(0) => return Ok(RowPolicy::None),
                Some(3) => Dialect::SqlServer,
                _ => return Ok(RowPolicy::Unknown),
            }
        }
        ConnectionKind::PostgresWire => {
            let known = session
                .query(
                    "SELECT CASE WHEN EXISTS (SELECT 1 FROM pg_catalog.pg_proc \
                     WHERE proname = 'row_security_active') THEN 1::int8 ELSE 0::int8 END",
                    &[],
                )
                .await?;
            match number(known.first().and_then(|r| r.first())) {
                Some(0) => return Ok(RowPolicy::None),
                Some(_) => Dialect::Postgres,
                None => return Ok(RowPolicy::Unknown),
            }
        }
        _ => return Ok(RowPolicy::None),
    };
    if !found(session, dialect, "rows", schema, table)
        .await?
        .is_empty()
    {
        return Ok(RowPolicy::Active);
    }
    // A policy this login may not see is not listed.
    if dialect == Dialect::SqlServer && !sees_definitions(session, schema).await? {
        return Ok(RowPolicy::Unknown);
    }
    Ok(RowPolicy::None)
}

/// How many rows of `child` a foreign key reaches, counted by `sql` through
/// `column`. `None` if a policy hides rows from the count or this login may
/// not count them: the key acts on them all the same.
pub(super) async fn child_rows(
    session: &mut dyn ChangeSession,
    child: &(String, String),
    column: &str,
    sql: &str,
) -> ChangeResult<Option<u64>> {
    let db = session.database_type();
    let (schema, table) = child;
    let text = |s: &str| SqlParam::String(s.to_string());
    // A refused query would end the transaction on these two.
    let may_read = match db.connection_kind() {
        ConnectionKind::PostgresWire => Some((
            "SELECT CASE WHEN EXISTS (SELECT 1 FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid \
             WHERE n.nspname::text = $1::text AND c.relname::text = $2::text AND a.attname::text = $3::text \
             AND has_schema_privilege(n.oid, 'USAGE') AND has_column_privilege(c.oid, a.attnum, 'SELECT')) \
             THEN 1::int8 ELSE 0::int8 END",
            vec![text(schema), text(table), text(column)],
        )),
        ConnectionKind::Tds => Some((
            "SELECT COALESCE(HAS_PERMS_BY_NAME(@P1, 'OBJECT', 'SELECT', @P2, 'COLUMN'), 0)",
            vec![text(&table_sql(db, schema, table)), text(column)],
        )),
        _ => None,
    };
    if let Some((right, params)) = may_read {
        let rows = session.query(right, &params).await?;
        if number(rows.first().and_then(|r| r.first())) != Some(1) {
            return Ok(None);
        }
    }
    if row_policy(session, schema, table).await? != RowPolicy::None {
        return Ok(None);
    }
    match session.query(sql, &[]).await {
        Ok(rows) => Ok(number(rows.first().and_then(|r| r.first()))),
        Err(error)
            if db.connection_kind() == ConnectionKind::MySqlWire
                && mysql_denied(&error.to_string()) =>
        {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

/// Whether MySQL refused a query for want of a right to a table or a column,
/// which leaves the transaction as it was. Other errors may end it.
fn mysql_denied(error: &str) -> bool {
    error.contains("ERROR 1142 (42000)") || error.contains("ERROR 1143 (42000)")
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use sqlly_core::{CellValue, StudioResult};

    /// Answers a query by the first text in it that is known.
    struct Server(DatabaseType, Vec<(&'static str, Vec<Vec<CellValue>>)>);

    #[async_trait]
    impl ChangeSession for Server {
        fn database_type(&self) -> DatabaseType {
            self.0
        }
        async fn query(&mut self, sql: &str, _: &[SqlParam]) -> StudioResult<Vec<Vec<CellValue>>> {
            let known = self.1.iter().find(|(part, _)| sql.contains(part));
            let rows = known.map(|(_, rows)| rows.clone()).unwrap_or_default();
            if rows == [row(&["FAILS"])] {
                return Err(sqlly_core::StudioError::QueryExecution("denied".into()));
            }
            Ok(rows)
        }
        async fn execute(&mut self, _: &str) -> StudioResult<u64> {
            unreachable!()
        }
        async fn batch(&mut self, _: &str) -> StudioResult<()> {
            unreachable!()
        }
    }

    fn row(cells: &[&str]) -> Vec<CellValue> {
        let text = |cell: &&str| match *cell {
            "NULL" => CellValue::Null,
            cell => CellValue::String(cell.to_string()),
        };
        cells.iter().map(text).collect()
    }

    async fn masks(db: DatabaseType, answers: Vec<(&'static str, Vec<Vec<CellValue>>)>) -> String {
        match check_masks(&mut Server(db, answers), "señas", "people").await {
            Ok(()) => String::new(),
            Err(error) => {
                assert!(error.key().is_some_and(|k| k.ends_with("masked_by_server")));
                let columns = error.0.arguments().find(|(name, _)| *name == "columns");
                columns.unwrap().1.to_string()
            }
        }
    }

    #[tokio::test]
    async fn a_table_with_values_the_server_masks_is_refused() {
        let version = || ("'is_masked', 'encryption_type'", vec![row(&["2"])]);
        let views = || ("sys.all_objects", vec![row(&["3"])]);
        let sql_server = DatabaseType::SqlServer;
        let own = |state| (state, vec![row(&["email"])]);
        let encrypted = vec![version(), views(), own("c.is_masked IS NULL")];
        assert_eq!(masks(sql_server, encrypted).await, "email");
        let no_views = vec![version(), own("COALESCE(c.is_masked, 1) = 1")];
        assert_eq!(masks(sql_server, no_views).await, "email");
        let shared = vec![
            row(&["mask", "señas", "people", "phone"]),
            row(&["mask", "señas", "other", "code"]),
            row(&["mask", "dbo", "people", "name"]),
        ];
        let answers = vec![version(), views(), ("SELECT 'mask'", shared)];
        assert_eq!(masks(sql_server, answers).await, "phone");
        assert_eq!(masks(sql_server, vec![version(), views()]).await, "");

        let columns = || ("a.attname", vec![row(&["id"]), row(&["email"])]);
        let role = |masked| ("pg_shseclabel", vec![row(&[masked])]);
        let postgres = DatabaseType::Postgres;
        let found = masks(postgres, vec![role("1"), columns()]).await;
        assert_eq!(found, "email, id");
        assert_eq!(masks(postgres, vec![role("0"), columns()]).await, "");
    }

    #[tokio::test]
    async fn rows_this_login_may_not_read_are_not_counted() {
        const COUNT: &str = "SELECT COUNT(*) FROM child";
        let count = async |db, answers| {
            let child = ("hid".to_string(), "children".to_string());
            let mut server = Server(db, answers);
            child_rows(&mut server, &child, "parent", COUNT).await
        };
        let counted = || (COUNT, vec![row(&["3"])]);
        let fails = || (COUNT, vec![row(&["FAILS"])]);
        for (db, right) in [
            (DatabaseType::Postgres, "has_column_privilege"),
            (DatabaseType::SqlServer, "'SELECT', @P2"),
        ] {
            let sees = |n| (right, vec![row(&[n])]);
            let rest = || ("'VIEW DEFINITION'", vec![row(&["0", "1"])]);
            assert_eq!(count(db, vec![sees("0"), fails()]).await.unwrap(), None);
            let no_policies = || ("proname = 'row_security_active'", vec![row(&["0"])]);
            let views = || ("sys.all_objects", vec![row(&["3"])]);
            let found = count(
                db,
                vec![sees("1"), views(), no_policies(), rest(), counted()],
            )
            .await;
            assert_eq!(found.unwrap(), Some(3), "{db:?}");
            assert!(
                count(db, vec![sees("1"), views(), no_policies(), rest(), fails()])
                    .await
                    .is_err()
            );
        }
        let found = count(DatabaseType::MySql, vec![counted()]).await;
        assert_eq!(found.unwrap(), Some(3));
        // An error that is not about rights is not passed over.
        assert!(count(DatabaseType::MySql, vec![fails()]).await.is_err());
        let refused = "Server error: `ERROR 1142 (42000): SELECT command denied to user";
        assert!(mysql_denied(refused));
        assert!(!mysql_denied(
            "Server error: `ERROR 1213 (40001): Deadlock found"
        ));
    }

    #[tokio::test]
    async fn a_row_policy_is_found_or_said_to_be_unknown() {
        let policy = async |db, answers| {
            let mut server = Server(db, answers);
            row_policy(&mut server, "señas", "people").await.unwrap()
        };
        let views = |n| ("sys.all_objects", vec![row(&[n])]);
        let sees = |n| ("'VIEW DEFINITION'", vec![row(&["0", n])]);
        let rows = |table| ("SELECT 'rows'", vec![row(&["rows", "señas", table, ""])]);
        let sql_server = DatabaseType::SqlServer;
        for (answers, want) in [
            (vec![views("3"), rows("people")], RowPolicy::Active),
            (vec![views("3"), rows("other"), sees("1")], RowPolicy::None),
            (vec![views("3"), sees("0")], RowPolicy::Unknown),
            (vec![views("3")], RowPolicy::Unknown),
            (vec![views("2"), sees("1")], RowPolicy::Unknown),
            (vec![views("0"), sees("0")], RowPolicy::None),
        ] {
            assert_eq!(policy(sql_server, answers).await, want);
        }
        let known = |n| ("pg_proc", vec![row(&[n])]);
        let postgres = DatabaseType::Postgres;
        let found = policy(postgres, vec![known("1"), rows("people")]).await;
        assert_eq!(found, RowPolicy::Active);
        assert_eq!(policy(postgres, vec![known("1")]).await, RowPolicy::None);
        assert_eq!(policy(postgres, vec![known("0")]).await, RowPolicy::None);
        assert_eq!(policy(DatabaseType::MySql, vec![]).await, RowPolicy::None);
    }

    /// Only a clear number says that there is nothing to look for.
    #[tokio::test]
    async fn an_answer_that_is_none_is_not_taken_for_a_no() {
        let sql_server = DatabaseType::SqlServer;
        let views = |cells: &[&str]| ("sys.all_objects", vec![row(cells)]);
        let sight = |cells: &[&str]| ("'VIEW DEFINITION'", vec![row(cells)]);
        let pg = |cells: &[&str]| ("pg_proc", vec![row(cells)]);
        let postgres = DatabaseType::Postgres;
        for (db, answers, want) in [
            (sql_server, vec![views(&["NULL"])], Some(RowPolicy::Unknown)),
            (sql_server, vec![], Some(RowPolicy::Unknown)),
            (sql_server, vec![views(&["FAILS"])], None),
            // One column where the shared query has two.
            (
                sql_server,
                vec![views(&["3"]), sight(&["1"])],
                Some(RowPolicy::Unknown),
            ),
            (
                sql_server,
                vec![views(&["3"]), sight(&["0", "NULL"])],
                Some(RowPolicy::Unknown),
            ),
            (sql_server, vec![views(&["3"]), sight(&["FAILS"])], None),
            (postgres, vec![pg(&["NULL"])], Some(RowPolicy::Unknown)),
            (postgres, vec![], Some(RowPolicy::Unknown)),
            (postgres, vec![pg(&["FAILS"])], None),
        ] {
            let told = format!("{db:?} {answers:?}");
            let found = row_policy(&mut Server(db, answers), "dbo", "people").await;
            assert_eq!(found.ok(), want, "{told}");
        }
        // Nor do masks go unnoticed.
        let own = ("COALESCE(c.is_masked, 1) = 1", vec![row(&["email"])]);
        assert_eq!(masks(sql_server, vec![own]).await, "email");
        let columns = ("a.attname", vec![row(&["email"])]);
        assert_eq!(masks(postgres, vec![columns]).await, "email");
    }

    #[tokio::test]
    async fn key_checks_must_be_on() {
        let (mysql, sqlite) = (DatabaseType::MySql, DatabaseType::Sqlite);
        for (db, answer, fine) in [
            (mysql, CellValue::I64(1), true),
            (mysql, CellValue::I64(0), false),
            (DatabaseType::TiDb, CellValue::I64(0), false),
            (sqlite, CellValue::I64(1), true),
            (sqlite, CellValue::Null, false),
        ] {
            let told = format!("{db:?} {answer:?}");
            let mut server = Server(db, vec![("foreign_key", vec![vec![answer]])]);
            let found = check_key_checks(&mut server).await;
            assert_eq!(found.is_ok(), fine, "{told}");
        }
    }

    #[tokio::test]
    async fn no_foreign_key_is_claimed_only_when_the_server_says_so() {
        let sees = |n| ("'VIEW DEFINITION'", vec![row(&["0", n])]);
        let refers = |n| ("TableHasForeignRef", vec![row(&[n])]);
        for (answers, hides) in [
            (vec![sees("1"), refers("1")], false),
            (vec![sees("0"), refers("0")], false),
            (vec![sees("0"), refers("1")], true),
            (vec![sees("0")], true),
        ] {
            let mut server = Server(DatabaseType::SqlServer, answers);
            let found = tds_hides_foreign_keys(&mut server, "dbo", "people").await;
            assert_eq!(found.unwrap(), hides);
        }
    }

    #[tokio::test]
    async fn a_right_taken_back_in_part_is_noticed() {
        let on = |n| ("partial_revokes", vec![row(&[n])]);
        let grants = |revoke: &str| {
            let all = "GRANT SELECT, TRIGGER ON *.* TO `desk`@`%`";
            ("SHOW GRANTS", vec![row(&[all]), row(&[revoke])])
        };
        let both = "REVOKE SELECT, TRIGGER ON `other`.* FROM `desk`@`%`";
        // Triggers of `other`, triggers of `own`, foreign keys.
        for (answers, hidden) in [
            (vec![on("0"), grants(both)], [false, false, false]),
            (vec![on("1"), grants(both)], [true, false, true]),
            (
                vec![
                    on("1"),
                    grants("REVOKE INSERT ON `other`.* FROM `desk`@`%`"),
                ],
                [false, false, false],
            ),
            (
                vec![
                    on("1"),
                    grants("REVOKE SELECT ON `mysql`.* FROM `desk`@`%`"),
                ],
                [false, false, false],
            ),
            (vec![on("1"), grants("REVOKE something else")], [true; 3]),
            (vec![on("1")], [true; 3]),
        ] {
            let mut server = Server(DatabaseType::MySql, answers);
            let found = mysql_revokes(&mut server).await;
            let any = |test: &dyn Fn(&Revoke) -> bool| {
                found.as_ref().is_none_or(|all| all.iter().any(test))
            };
            let told = [
                any(&|r| r.hides_triggers_of("Other")),
                any(&|r| r.hides_triggers_of("own")),
                any(&Revoke::hides_foreign_keys),
            ];
            assert_eq!(told, hidden, "{found:?}");
        }
    }
}
