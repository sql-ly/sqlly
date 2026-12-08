//! CREATE / ALTER scripts for a designed view, per engine.

use sqlly_lang::sqlmodel::{ConnectionKind, DatabaseType};

use super::parse::ViewDefinition;

/// What saving the designed view does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewSaveMode {
    /// A new view (`CREATE VIEW`).
    Create,
    /// Replace the definition of the view the designer was opened on.
    Alter,
}

/// Engines whose views the designer can read and save: SQL Server,
/// PostgreSQL, MySQL / MariaDB and SQLite (plus their wire relatives).
pub fn view_designer_supported(db: DatabaseType) -> bool {
    matches!(
        db.connection_kind(),
        ConnectionKind::Tds
            | ConnectionKind::PostgresWire
            | ConnectionKind::MySqlWire
            | ConnectionKind::SqliteFile
            | ConnectionKind::HranaHttp
    )
}

fn qualified(db: DatabaseType, schema: &str, name: &str) -> String {
    let schema = schema.trim();
    if schema.is_empty() {
        db.quote_identifier(name.trim())
    } else {
        format!(
            "{}.{}",
            db.quote_identifier(schema),
            db.quote_identifier(name.trim())
        )
    }
}

/// The script that saves `select_sql` as the view `schema.name`.
///
/// `original` is the definition the designer was opened on; an ALTER keeps
/// its options (`WITH SCHEMABINDING`, MySQL `ALGORITHM`/`DEFINER`/`SQL
/// SECURITY`, `WITH CHECK OPTION`) so saving changes only the SELECT.
///
/// - SQL Server: `CREATE VIEW` / `ALTER VIEW`.
/// - PostgreSQL, MySQL / MariaDB: `CREATE VIEW` / `CREATE OR REPLACE VIEW`.
/// - SQLite (no in-place alter): `CREATE VIEW`, or `DROP VIEW` + `CREATE
///   VIEW` inside one savepoint (see [`SQLITE_SAVEPOINT`]).
pub fn view_ddl(
    db: DatabaseType,
    mode: ViewSaveMode,
    schema: &str,
    name: &str,
    select_sql: &str,
    original: Option<&ViewDefinition>,
) -> String {
    script(db, mode, schema, name, select_sql, original, None)
}

/// PostgreSQL's way past `CREATE OR REPLACE VIEW`, which refuses to drop,
/// rename or reorder a view's columns: `DROP VIEW` + `CREATE VIEW` in one
/// transaction. Opt-in only, because the view's grants and comments go
/// with it. There is no `CASCADE`: a view other objects depend on stays
/// put and the transaction fails instead.
///
/// `in_rollback_wrap` is whether the connection's safety settings will run
/// the script inside a rolled-back transaction. That wrap refuses a script
/// with its own `BEGIN` / `COMMIT`, and PostgreSQL only accepts `SAVEPOINT`
/// inside a transaction block, so neither form fits both cases: under the
/// wrap the two statements go bare (the wrap's transaction already makes
/// them atomic), otherwise they get their own `BEGIN` … `COMMIT`.
pub fn view_recreate_ddl(
    db: DatabaseType,
    schema: &str,
    name: &str,
    select_sql: &str,
    original: Option<&ViewDefinition>,
    in_rollback_wrap: bool,
) -> String {
    let recreate = if in_rollback_wrap {
        Recreate::Bare
    } else {
        Recreate::OwnTransaction
    };
    script(
        db,
        ViewSaveMode::Alter,
        schema,
        name,
        select_sql,
        original,
        Some(recreate),
    )
}

/// How a PostgreSQL drop-and-recreate alter is delimited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Recreate {
    /// `BEGIN; DROP …; CREATE …; COMMIT;`
    OwnTransaction,
    /// `DROP …; CREATE …;` for a run already inside the rollback wrap.
    Bare,
}

/// The savepoint SQLite's drop-and-create alter runs in. Not `BEGIN` /
/// `COMMIT`: a connection whose safety settings wrap every run in a
/// rolled-back transaction refuses a script that commits (and SQLite
/// rejects a nested `BEGIN`), while a savepoint nests inside that wrap and,
/// with no wrap, opens and commits a transaction of its own.
pub const SQLITE_SAVEPOINT: &str = "sqlly_view_designer";

/// True when `db` speaks PostgreSQL, the only engine family the
/// drop-and-recreate alter is offered for.
pub fn recreate_offered(db: DatabaseType) -> bool {
    db.connection_kind() == ConnectionKind::PostgresWire
}

fn script(
    db: DatabaseType,
    mode: ViewSaveMode,
    schema: &str,
    name: &str,
    select_sql: &str,
    original: Option<&ViewDefinition>,
    recreate: Option<Recreate>,
) -> String {
    let target = qualified(db, schema, name);
    let select = select_sql.trim().trim_end_matches(';').trim_end();
    let kept = original.filter(|_| mode == ViewSaveMode::Alter);
    let create_options = kept
        .map(|o| o.create_options.trim())
        .filter(|o| !o.is_empty())
        .map(|o| format!("{o} "))
        .unwrap_or_default();
    let with_options = kept
        .map(|o| o.with_options.trim())
        .filter(|o| !o.is_empty())
        .map(|o| format!(" {o}"))
        .unwrap_or_default();
    let check = kept
        .and_then(|o| o.check_option.as_deref())
        .map(|c| format!("\n{}", c.trim()))
        .unwrap_or_default();
    let body = |verb: &str| {
        format!("{verb} {create_options}VIEW {target}{with_options} AS\n{select}{check};")
    };
    match (db.connection_kind(), mode) {
        (_, ViewSaveMode::Create) => body("CREATE"),
        (ConnectionKind::Tds, ViewSaveMode::Alter) => body("ALTER"),
        (ConnectionKind::SqliteFile | ConnectionKind::HranaHttp, ViewSaveMode::Alter) => {
            format!(
                "SAVEPOINT {SQLITE_SAVEPOINT};\nDROP VIEW IF EXISTS {target};\n{}\nRELEASE {SQLITE_SAVEPOINT};",
                body("CREATE")
            )
        }
        (ConnectionKind::PostgresWire, ViewSaveMode::Alter) => match recreate {
            Some(Recreate::OwnTransaction) => {
                format!("BEGIN;\nDROP VIEW {target};\n{}\nCOMMIT;", body("CREATE"))
            }
            Some(Recreate::Bare) => format!("DROP VIEW {target};\n{}", body("CREATE")),
            None => body("CREATE OR REPLACE"),
        },
        (_, ViewSaveMode::Alter) => body("CREATE OR REPLACE"),
    }
}

/// A fetched MySQL / MariaDB definition (`CREATE OR REPLACE VIEW … AS …`,
/// rebuilt from `information_schema`, which leaves the view's options out)
/// with `options` (`DEFINER=… SQL SECURITY …`) put back after `CREATE OR
/// REPLACE`, so the designer reads them and Alter View keeps them. A
/// definition that doesn't start that way (it already names options) is
/// returned unchanged.
pub fn with_create_options(definition: &str, options: &str) -> String {
    const HEAD: &str = "CREATE OR REPLACE VIEW ";
    let options = options.trim();
    let lead = definition.len() - definition.trim_start().len();
    let rest = &definition[lead..];
    let starts_plain = rest
        .get(..HEAD.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(HEAD));
    if options.is_empty() || !starts_plain {
        return definition.to_string();
    }
    format!(
        "{}CREATE OR REPLACE {options} VIEW {}",
        &definition[..lead],
        &rest[HEAD.len()..]
    )
}
