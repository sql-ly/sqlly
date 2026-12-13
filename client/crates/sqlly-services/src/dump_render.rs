//! Pure dump rendering: options, ordering, and SQL text generation (no I/O).

use crate::scripting::dependency::{DependencyOrder, ScriptObject, topological_order};
use chrono::{DateTime, Utc};
use sqlly_core::{CellValue, ObjectKind};
use sqlly_lang::sqllex::{CommentShape, StrictLexer, TokenKind};
use sqlly_lang::sqlmodel::{ConnectionKind, DatabaseType, Dialect};

use crate::metadata::ForeignKeyRow;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum DumpContent {
    StructureOnly,
    DataOnly,
    StructureAndData,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum DumpLayout {
    SingleFile,
    FilePerObject,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DumpOptions {
    pub content: DumpContent,
    pub layout: DumpLayout,
    pub drop_if_exists: bool,
    pub include_views: bool,
    pub include_routines: bool,
    pub include_sequences: bool,
    pub include_triggers: bool,
    pub batch_size: usize,
    pub schemas: Option<Vec<String>>,
    /// Qualified object labels (`schema.name`) the dump is scoped to, e.g. a
    /// Deploy Cart group. `None` dumps every enumerated object.
    #[serde(default)]
    pub objects: Option<Vec<String>>,
    /// The subset of `objects` whose table data is written. `None` writes data
    /// for every in-scope table; `Some` restricts INSERTs to the listed tables
    /// while structure still covers the whole scope.
    #[serde(default)]
    pub data_objects: Option<Vec<String>>,
    /// An explicit structure order: qualified labels (`schema.name`) in the
    /// order their CREATE statements (and, per object, their numbered
    /// files) are written. A Deploy Cart passes its dependency order here
    /// so per-object files match the single script. In-scope objects the
    /// list does not name follow in the pipeline's own order. `None` keeps
    /// the pipeline's order (tables by foreign key, then views and routines
    /// by name).
    #[serde(default)]
    pub structure_order: Option<Vec<String>>,
    /// PostgreSQL: follow each table's, view's, and routine's CREATE with the
    /// GRANT / REVOKE statements that recreate its privileges (including
    /// REVOKEs of PostgreSQL's implicit defaults). Off by default, as the
    /// grantee roles may not exist where the dump is restored.
    #[serde(default)]
    pub include_privileges: bool,
    /// Start the script by creating the database (and dropping it first when
    /// `drop_if_exists` is on) and switching into it. Honored only where a
    /// plain SQL script can do that; see [`create_database_supported`].
    #[serde(default)]
    pub create_database: bool,
    /// Run the whole script as one transaction. Honored only where that is
    /// really atomic (see [`transaction_wrap_supported`]) and only in a
    /// single file: split across per-object files, BEGIN and COMMIT would
    /// sit in separate files that need not run in one session.
    #[serde(default)]
    pub wrap_in_transaction: bool,
    /// SQL Server: when the dump drops and recreates its database, first
    /// put the database in single-user mode, rolling back and disconnecting
    /// every other session, so DROP DATABASE does not fail on open
    /// connections. Honored only with `create_database` and
    /// `drop_if_exists`; see [`DumpOptions::disconnects_sessions`].
    #[serde(default)]
    pub disconnect_sessions: bool,
}

impl Default for DumpOptions {
    fn default() -> Self {
        Self {
            content: DumpContent::StructureAndData,
            layout: DumpLayout::SingleFile,
            drop_if_exists: false,
            include_views: true,
            include_routines: true,
            include_sequences: true,
            include_triggers: true,
            batch_size: 500,
            schemas: None,
            objects: None,
            data_objects: None,
            structure_order: None,
            include_privileges: false,
            create_database: false,
            wrap_in_transaction: false,
            disconnect_sessions: false,
        }
    }
}

impl DumpOptions {
    pub fn effective_batch_size(&self, db: DatabaseType) -> usize {
        let clamped = self.batch_size.clamp(1, 5000);
        if db.connection_kind() == ConnectionKind::Tds {
            clamped.min(1000)
        } else {
            clamped
        }
    }

    /// Whether the built-in dump writes CREATE DATABASE for `db`: the option
    /// is on, the dump carries structure (a data-only dump into a database
    /// with no tables would fail on its first INSERT), and the engine can
    /// create and switch databases from a plain script.
    pub fn creates_database(&self, db: DatabaseType) -> bool {
        self.create_database
            && self.content != DumpContent::DataOnly
            && create_database_supported(db)
    }

    /// Whether the built-in dump wraps its body in a transaction for `db`:
    /// the engine supports it and the dump is one file (see
    /// [`DumpOptions::wrap_in_transaction`]).
    pub fn wraps_in_transaction(&self, db: DatabaseType) -> bool {
        self.wrap_in_transaction
            && self.layout == DumpLayout::SingleFile
            && transaction_wrap_supported(db, self.content)
    }

    /// Whether the built-in dump puts the database in single-user mode
    /// before dropping it: the option is on and the dump really drops and
    /// recreates the database on an engine that needs it.
    pub fn disconnects_sessions(&self, db: DatabaseType) -> bool {
        self.disconnect_sessions
            && self.drop_if_exists
            && self.creates_database(db)
            && disconnect_sessions_supported(db)
    }
}

/// Engines where dropping the dump's database needs the other sessions
/// disconnected first: SQL Server refuses DROP DATABASE while anyone else
/// is connected, and `SET SINGLE_USER WITH ROLLBACK IMMEDIATE` clears them.
/// MySQL/MariaDB drop databases regardless of other sessions.
pub fn disconnect_sessions_supported(db: DatabaseType) -> bool {
    db.connection_kind() == ConnectionKind::Tds && create_database_supported(db)
}

/// Engines whose plain SQL dump can create its database and switch into it.
/// SQL Server (`CREATE DATABASE` … `USE`) and MySQL/MariaDB (`CREATE DATABASE
/// IF NOT EXISTS` … `USE`) can. PostgreSQL cannot: switching databases needs
/// psql's `\connect`, which is not SQL and fails when the script runs
/// anywhere else (pg_dump `--create` covers it for plain-format backups).
/// Azure SQL Database has no `USE`, PlanetScale creates databases outside
/// SQL, and file engines (SQLite, DuckDB) have no database to create.
pub fn create_database_supported(db: DatabaseType) -> bool {
    match db.connection_kind() {
        ConnectionKind::Tds => db == DatabaseType::SqlServer,
        ConnectionKind::MySqlWire => db != DatabaseType::PlanetScale,
        _ => false,
    }
}

/// Whether the engine's vendor tool can start its backup with CREATE
/// DATABASE: mysqldump through `--databases`, pg_dump through `--create` in
/// the plain format only (pg_dump ignores it for custom and tar archives,
/// where pg_restore decides). Only for structure-carrying dumps, as with
/// [`DumpOptions::creates_database`].
pub fn native_create_database_supported(
    db: DatabaseType,
    content: DumpContent,
    pg_plain: bool,
) -> bool {
    if content == DumpContent::DataOnly {
        return false;
    }
    match db.connection_kind() {
        ConnectionKind::PostgresWire => pg_plain,
        ConnectionKind::MySqlWire => db != DatabaseType::PlanetScale,
        _ => false,
    }
}

/// Engines where wrapping the dump in one transaction makes it
/// all-or-nothing. PostgreSQL and SQL Server roll DDL back with the data.
/// MySQL/MariaDB commit every CREATE and DROP on their own, so only a
/// data-only dump is really atomic there. SQLite and DuckDB dumps are always
/// one transaction already, and CockroachDB restricts schema changes inside
/// explicit transactions, so the option is not offered for them.
pub fn transaction_wrap_supported(db: DatabaseType, content: DumpContent) -> bool {
    match db.connection_kind() {
        ConnectionKind::Tds => true,
        ConnectionKind::PostgresWire => db != DatabaseType::CockroachDb,
        ConnectionKind::MySqlWire => content == DumpContent::DataOnly,
        _ => false,
    }
}

/// Database-level defaults read from the source database, so CREATE
/// DATABASE recreates them (MySQL character set and collation, SQL Server
/// collation). Either may be missing; the server default is used then.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DatabaseDefaults {
    pub charset: Option<String>,
    pub collation: Option<String>,
}

/// A character set or collation name as it may be spliced into DDL: ASCII
/// letters, digits and `_` only. Anything else is dropped (the server
/// default applies) rather than quoted, as neither engine quotes these.
fn ddl_name(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|v| {
        !v.is_empty() && v.len() <= 128 && v.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// The statements that create `database` and switch the script into it,
/// dropping it first when `drop` is set (on SQL Server, after putting it in
/// single-user mode when `disconnect` is also set). Empty for engines
/// outside [`create_database_supported`].
pub fn create_database_script(
    db: DatabaseType,
    database: &str,
    drop: bool,
    disconnect: bool,
    defaults: &DatabaseDefaults,
) -> String {
    if !create_database_supported(db) {
        return String::new();
    }
    let name = db.quote_identifier(database);
    let mut out = String::new();
    match db.connection_kind() {
        ConnectionKind::Tds => {
            // CREATE/DROP DATABASE run from master, never inside the
            // database they touch; the `IF DB_ID` guards keep both safe to
            // rerun on any SQL Server version.
            let literal = db.string_literal(database);
            out.push_str("USE [master];\nGO\n");
            if drop {
                // Other sessions make DROP DATABASE fail; single-user mode
                // with ROLLBACK IMMEDIATE rolls their work back and closes
                // them. Same batch as the DROP, so nobody reconnects between.
                if disconnect {
                    out.push_str(&format!(
                        "IF DB_ID({literal}) IS NOT NULL ALTER DATABASE {name} SET SINGLE_USER WITH ROLLBACK IMMEDIATE;\n"
                    ));
                }
                out.push_str(&format!(
                    "IF DB_ID({literal}) IS NOT NULL DROP DATABASE {name};\nGO\n"
                ));
            }
            let collate = ddl_name(defaults.collation.as_deref())
                .map(|c| format!(" COLLATE {c}"))
                .unwrap_or_default();
            out.push_str(&format!(
                "IF DB_ID({literal}) IS NULL CREATE DATABASE {name}{collate};\nGO\n"
            ));
            out.push_str(&format!("USE {name};\nGO\n"));
        }
        ConnectionKind::MySqlWire => {
            if drop {
                out.push_str(&format!("DROP DATABASE IF EXISTS {name};\n"));
            }
            let mut create = format!("CREATE DATABASE IF NOT EXISTS {name}");
            if let Some(charset) = ddl_name(defaults.charset.as_deref()) {
                create.push_str(&format!(" DEFAULT CHARACTER SET {charset}"));
            }
            if let Some(collation) = ddl_name(defaults.collation.as_deref()) {
                create.push_str(&format!(" COLLATE {collation}"));
            }
            out.push_str(&create);
            out.push_str(&format!(";\nUSE {name};\n\n"));
        }
        _ => {}
    }
    out
}

/// SQL Server batch guard written after every `GO` of a wrapped dump. A
/// runtime error under XACT_ABORT rolls the transaction back and ends only
/// its batch, and a batch that fails to compile leaves the transaction open;
/// either way the next batches would still run. This stops them: once an
/// error is seen or the transaction is gone, NOEXEC makes every later batch
/// compile without running, until the closing batch reports the failure.
pub const TDS_TRANSACTION_GUARD: &str = "IF @@ERROR <> 0 OR XACT_STATE() <> 1 SET NOEXEC ON;";

/// Opening statements of a wrapped dump.
pub fn transaction_begin(db: DatabaseType) -> String {
    match db.connection_kind() {
        ConnectionKind::Tds => "SET XACT_ABORT ON;\nBEGIN TRANSACTION;\nGO\n".into(),
        ConnectionKind::MySqlWire => "START TRANSACTION;\n".into(),
        _ => "BEGIN;\n".into(),
    }
}

/// Closing statements of a wrapped dump. On SQL Server the last batch turns
/// NOEXEC back off, rolls back whatever is left open, and raises an error
/// when an earlier batch failed, so the runner reports the failure.
pub fn transaction_commit(db: DatabaseType) -> String {
    match db.connection_kind() {
        // While NOEXEC is on, `SET @dump_committed = 1` does not run, so the
        // flag stays NULL exactly when an earlier batch failed.
        ConnectionKind::Tds => "COMMIT TRANSACTION;\nGO\n\
             DECLARE @dump_committed bit;\n\
             SET @dump_committed = 1;\n\
             SET NOEXEC OFF;\n\
             IF @dump_committed IS NULL\n\
             BEGIN\n\
             \x20   IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION;\n\
             \x20   RAISERROR(N'The dump stopped at an error and every change it made was rolled back.', 16, 1);\n\
             END\n\
             GO\n"
            .into(),
        _ => "COMMIT;\n".into(),
    }
}

/// Everything a dump writes after its header comments and before the first
/// object: the session settings, CREATE DATABASE, and BEGIN, as `opts`
/// asks and `db` supports.
pub fn script_opening(
    db: DatabaseType,
    database: &str,
    opts: &DumpOptions,
    defaults: &DatabaseDefaults,
) -> String {
    let mut out = session_prelude(db);
    if opts.creates_database(db) {
        out.push_str(&create_database_script(
            db,
            database,
            opts.drop_if_exists,
            opts.disconnects_sessions(db),
            defaults,
        ));
    }
    if opts.wraps_in_transaction(db) {
        out.push_str(&transaction_begin(db));
    }
    out
}

/// Everything a dump writes after its last object: COMMIT (when wrapped)
/// and the session settings reset.
pub fn script_closing(db: DatabaseType, opts: &DumpOptions) -> String {
    let mut out = String::new();
    if opts.wraps_in_transaction(db) {
        out.push_str(&transaction_commit(db));
    }
    out.push_str(&session_epilogue(db));
    out
}

/// The text that ends one batch: `GO` on SQL Server (followed by
/// [`TDS_TRANSACTION_GUARD`] in a wrapped dump), a blank line elsewhere.
pub fn batch_end(db: DatabaseType, guarded: bool) -> String {
    match batch_separator(db) {
        "" => "\n".into(),
        sep if guarded => format!("{sep}\n{TDS_TRANSACTION_GUARD}\n{sep}\n"),
        sep => format!("{sep}\n"),
    }
}

/// Guard the `GO` lines inside a fetched SQL Server definition (a table's
/// triggers come after their own `GO`) the way [`batch_end`] guards the
/// dump's own, so a failure there stops a wrapped dump too.
pub fn guard_batches(db: DatabaseType, body: &str, guarded: bool) -> String {
    if !guarded || db.connection_kind() != ConnectionKind::Tds {
        return body.to_string();
    }
    let mut out = String::with_capacity(body.len());
    for piece in body.split_inclusive('\n') {
        let line = piece.trim_end_matches(['\r', '\n']);
        if line.trim().eq_ignore_ascii_case("GO") {
            out.push_str(line);
            out.push('\n');
            out.push_str(TDS_TRANSACTION_GUARD);
            out.push('\n');
            out.push_str(line);
            out.push_str(&piece[line.len()..]);
        } else {
            out.push_str(piece);
        }
    }
    out
}

pub fn dump_header(
    db: DatabaseType,
    database: &str,
    generated_at: DateTime<Utc>,
    opts: &DumpOptions,
) -> String {
    let content = match opts.content {
        DumpContent::StructureOnly => "structure only",
        DumpContent::DataOnly => "data only",
        DumpContent::StructureAndData => "structure and data",
    };
    let layout = match opts.layout {
        DumpLayout::SingleFile => "single file",
        DumpLayout::FilePerObject => "one file per object",
    };
    format!(
        "-- SQLLY database dump\n\
         -- Version: {}\n\
         -- Engine: {:?}\n\
         -- Database: {database}\n\
         -- Generated: {}\n\
         -- Content: {content}\n\
         -- Layout: {layout}\n\
         -- Drop if exists: {}\n\
         -- Include views: {}\n\
         -- Include routines: {}\n\
         -- Include triggers: {}\n\
         -- Include sequences: {}\n\
         -- Batch size: {}\n",
        env!("CARGO_PKG_VERSION"),
        db,
        generated_at.format("%Y-%m-%dT%H:%M:%SZ"),
        opts.drop_if_exists,
        opts.include_views,
        opts.include_routines,
        opts.include_triggers,
        opts.include_sequences,
        opts.batch_size,
    ) + if opts.include_privileges {
        "-- Include privileges: true\n"
    } else {
        ""
    } + if opts.creates_database(db) {
        "-- Create database: true\n"
    } else {
        ""
    } + if opts.disconnects_sessions(db) {
        "-- Disconnect other sessions: true\n"
    } else {
        ""
    } + if opts.wraps_in_transaction(db) {
        "-- Wrap in transaction: true\n"
    } else {
        ""
    }
}

pub fn session_prelude(db: DatabaseType) -> String {
    match db.connection_kind() {
        ConnectionKind::Tds => "SET NOCOUNT ON;\n".into(),
        ConnectionKind::MySqlWire => "SET FOREIGN_KEY_CHECKS=0;\nSET NAMES utf8mb4;\n".into(),
        ConnectionKind::PostgresWire => {
            "SET client_encoding = 'UTF8';\nSET session_replication_role = replica;\n".into()
        }
        ConnectionKind::SqliteFile | ConnectionKind::HranaHttp => {
            "PRAGMA foreign_keys=OFF;\nBEGIN TRANSACTION;\n".into()
        }
        // DuckDB has no switch to defer foreign-key checks; the dump writes
        // parents before children, so one transaction is all it needs.
        ConnectionKind::DuckDbFile => "BEGIN TRANSACTION;\n".into(),
        _ => String::new(),
    }
}

pub fn session_epilogue(db: DatabaseType) -> String {
    match db.connection_kind() {
        ConnectionKind::MySqlWire => "SET FOREIGN_KEY_CHECKS=1;\n".into(),
        ConnectionKind::PostgresWire => "SET session_replication_role = DEFAULT;\n".into(),
        ConnectionKind::SqliteFile | ConnectionKind::HranaHttp | ConnectionKind::DuckDbFile => {
            "COMMIT;\n".into()
        }
        _ => String::new(),
    }
}

pub fn batch_separator(db: DatabaseType) -> &'static str {
    if db.connection_kind() == ConnectionKind::Tds {
        "GO"
    } else {
        ""
    }
}

fn qualified(db: DatabaseType, schema: Option<&str>, name: &str) -> String {
    match schema.filter(|s| !s.is_empty()) {
        Some(schema) => format!(
            "{}.{}",
            db.quote_identifier(schema),
            db.quote_identifier(name)
        ),
        None => db.quote_identifier(name),
    }
}

pub fn drop_statement(
    db: DatabaseType,
    kind: ObjectKind,
    schema: Option<&str>,
    name: &str,
) -> String {
    let q = qualified(db, schema, name);
    let stmt = match kind {
        ObjectKind::Table => format!("DROP TABLE IF EXISTS {q}"),
        ObjectKind::View => format!("DROP VIEW IF EXISTS {q}"),
        ObjectKind::StoredProcedure => format!("DROP PROCEDURE IF EXISTS {q}"),
        ObjectKind::ScalarFunction | ObjectKind::TableFunction | ObjectKind::AggregateFunction => {
            format!("DROP FUNCTION IF EXISTS {q}")
        }
        ObjectKind::Trigger => format!("DROP TRIGGER IF EXISTS {q}"),
        _ => return format!("-- DROP not supported for {kind:?} {q}"),
    };
    format!("{stmt};")
}

/// Writes one SQL literal directly into `out` without intermediate allocations.
pub fn write_sql_literal(
    out: &mut String,
    db: DatabaseType,
    value: &CellValue,
    itoa_buf: &mut itoa::Buffer,
    ryu_buf: &mut ryu::Buffer,
) {
    match value {
        CellValue::Null => out.push_str("NULL"),
        CellValue::Bool(b) => out.push_str(db.bool_literal(*b)),
        CellValue::I64(v) => out.push_str(itoa_buf.format(*v)),
        // Infinity and NaN restore as themselves where the engine's float
        // can hold them (a bare NULL lost them without a word).
        CellValue::F64(v) => crate::report::format::write_float_sql_literal(out, db, *v, ryu_buf),
        CellValue::String(s) => db.write_string_literal(out, s),
        CellValue::Bytes(b) => db.write_bytes_literal(out, b),
    }
}

pub fn sql_literal_for(db: DatabaseType, value: &CellValue) -> String {
    let mut out = String::new();
    let mut itoa_buf = itoa::Buffer::new();
    let mut ryu_buf = ryu::Buffer::new();
    write_sql_literal(&mut out, db, value, &mut itoa_buf, &mut ryu_buf);
    out
}

/// Precomputes `INSERT INTO <table_q> (<cols>) VALUES ` once per table so
/// repeated batch renders skip re-quoting the table and column list.
pub fn insert_batch_prefix(
    db: DatabaseType,
    schema: Option<&str>,
    table: &str,
    columns: &[String],
) -> String {
    let table_q = qualified(db, schema, table);
    let mut out = String::with_capacity(
        "INSERT INTO ".len() + table_q.len() + " () VALUES ".len() + columns.len() * 16,
    );
    out.push_str("INSERT INTO ");
    out.push_str(&table_q);
    out.push_str(" (");
    for (i, c) in columns.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str(&db.quote_identifier(c));
    }
    out.push_str(") VALUES ");
    out
}

/// Appends one multi-row `INSERT` batch directly into `out` using a precomputed
/// `prefix` from [`insert_batch_prefix`], avoiding all per-cell and per-row
/// intermediate allocations.
pub fn render_insert_batch_with_prefix_into(
    out: &mut String,
    db: DatabaseType,
    prefix: &str,
    rows: &[Vec<CellValue>],
) {
    if rows.is_empty() {
        return;
    }
    let cols = rows.first().map_or(0, Vec::len);
    out.reserve(prefix.len() + rows.len() * (cols * 12 + 4) + 2);
    out.push_str(prefix);
    let mut itoa_buf = itoa::Buffer::new();
    let mut ryu_buf = ryu::Buffer::new();
    for (ri, row) in rows.iter().enumerate() {
        if ri > 0 {
            out.push_str(", ");
        }
        out.push('(');
        for (ci, val) in row.iter().enumerate() {
            if ci > 0 {
                out.push_str(", ");
            }
            write_sql_literal(out, db, val, &mut itoa_buf, &mut ryu_buf);
        }
        out.push(')');
    }
    out.push(';');
}

/// Renders one multi-row `INSERT` batch using a precomputed `prefix` from
/// [`insert_batch_prefix`].
pub fn render_insert_batch_with_prefix(
    db: DatabaseType,
    prefix: &str,
    rows: &[Vec<CellValue>],
) -> String {
    let mut out = String::new();
    render_insert_batch_with_prefix_into(&mut out, db, prefix, rows);
    out
}

pub fn render_insert_batch(
    db: DatabaseType,
    schema: Option<&str>,
    table: &str,
    columns: &[String],
    rows: &[Vec<CellValue>],
) -> String {
    if rows.is_empty() {
        return String::new();
    }
    let prefix = insert_batch_prefix(db, schema, table, columns);
    render_insert_batch_with_prefix(db, &prefix, rows)
}

/// DuckDB has no `setval`; the one way to move a sequence past the ids a
/// restore loads is to draw from it once per row: `nextval` runs for each
/// element of `range(MAX(id))`, so a fresh sequence ends exactly at the
/// highest loaded id (an already-advanced one only gains gaps). The
/// sequence name is spliced in as a constant because DuckDB rejects a
/// non-constant `nextval` argument.
pub fn duckdb_sequence_advance_sql(
    db: DatabaseType,
    qualified_table: &str,
    column: &str,
    sequence: &str,
) -> String {
    format!(
        "SELECT nextval('{}') FROM range((SELECT COALESCE(MAX({}), 0) FROM {qualified_table}));",
        sequence.replace('\'', "''"),
        db.quote_identifier(column)
    )
}

pub fn identity_guard(db: DatabaseType, qualified: &str, on: bool) -> Option<String> {
    if db.connection_kind() != ConnectionKind::Tds {
        return None;
    }
    Some(if on {
        format!("SET IDENTITY_INSERT {qualified} ON;")
    } else {
        format!("SET IDENTITY_INSERT {qualified} OFF;")
    })
}

pub fn table_key(schema: &str, name: &str) -> String {
    if schema.is_empty() {
        name.to_string()
    } else {
        format!("{schema}.{name}")
    }
}

pub fn order_tables(tables: &[(String, String)], fks: &[ForeignKeyRow]) -> DependencyOrder {
    let table_keys: std::collections::BTreeSet<String> = tables
        .iter()
        .map(|(schema, name)| table_key(schema, name))
        .collect();

    let mut deps_by_table: std::collections::BTreeMap<String, std::collections::BTreeSet<String>> =
        table_keys
            .iter()
            .map(|k| (k.clone(), std::collections::BTreeSet::new()))
            .collect();

    for fk in fks {
        let child = table_key(&fk.from_schema, &fk.from_table);
        let parent = table_key(&fk.to_schema, &fk.to_table);
        if table_keys.contains(&child) && table_keys.contains(&parent) && child != parent {
            deps_by_table.entry(child).or_default().insert(parent);
        }
    }

    let objects: Vec<ScriptObject> = deps_by_table
        .into_iter()
        .map(|(key, deps)| ScriptObject::new(key, deps.into_iter().collect()))
        .collect();

    topological_order(&objects)
}

/// Prepare one fetched object definition for a script that will be run back
/// through a client. MySQL/MariaDB procedures, functions, triggers, and
/// events carry `;`-terminated statements inside their bodies, so the
/// `mysql` client (and SQLly's own splitter) would cut them at the first
/// inner `;`: those are wrapped in `DELIMITER $$ … $$` / `DELIMITER ;`.
/// Every other object, and every other engine, is returned as is.
pub fn script_definition(db: DatabaseType, kind: &ObjectKind, body: &str) -> String {
    let programmable = matches!(
        kind,
        ObjectKind::StoredProcedure
            | ObjectKind::ScalarFunction
            | ObjectKind::TableFunction
            | ObjectKind::AggregateFunction
            | ObjectKind::Trigger
            | ObjectKind::Event
    );
    if db.connection_kind() != ConnectionKind::MySqlWire || !programmable {
        return body.to_string();
    }
    let statement = body.trim_end().trim_end_matches(';').trim_end();
    let delimiter = ["$$", "//", "~~"]
        .into_iter()
        .find(|d| !statement.contains(d))
        .unwrap_or("$$");
    // A body whose last line is a `-- note` or `# note` comment would
    // swallow a delimiter written on that same line, so it goes on its own.
    let gap = if ends_with_line_comment(Dialect::MySql, statement) {
        "\n"
    } else {
        ""
    };
    format!("DELIMITER {delimiter}\n{statement}{gap}{delimiter}\nDELIMITER ;\n")
}

/// Whether the last token of `text` (whitespace aside) is a `--` or, on
/// MySQL/MariaDB, `#` line comment — the case where anything appended on
/// that line (`;`, a `DELIMITER` tag) becomes part of the comment. Strings
/// and quoted identifiers are respected: a `--` inside a literal is code.
pub(crate) fn ends_with_line_comment(dialect: Dialect, text: &str) -> bool {
    StrictLexer::tokenize(text, dialect)
        .iter()
        .rev()
        .find(|t| t.kind != TokenKind::Whitespace)
        .is_some_and(|t| t.kind == TokenKind::Comment(CommentShape::Line))
}

pub fn write_separator(out: &mut String, db: DatabaseType) {
    let sep = batch_separator(db);
    if sep.is_empty() {
        out.push('\n');
    } else {
        out.push_str(sep);
        out.push('\n');
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::ConnectionProfile;

    /// A dumped `double precision` Infinity used to come back as NULL.
    #[test]
    fn dump_inserts_keep_non_finite_floats_where_the_engine_can() {
        let rows = vec![vec![
            CellValue::F64(f64::INFINITY),
            CellValue::F64(f64::NAN),
            CellValue::F64(1.5),
        ]];
        let cols = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let pg = render_insert_batch(DatabaseType::Postgres, Some("public"), "t", &cols, &rows);
        assert!(
            pg.ends_with("VALUES ('Infinity'::float8, 'NaN'::float8, 1.5);"),
            "{pg}"
        );
        let tds = render_insert_batch(DatabaseType::SqlServer, Some("dbo"), "t", &cols, &rows);
        assert!(
            tds.ends_with("VALUES (NULL /* Infinity */, NULL /* NaN */, 1.5);"),
            "{tds}"
        );
    }

    #[test]
    fn privileges_are_off_by_default_and_named_in_the_header_when_on() {
        let opts = DumpOptions::default();
        assert!(!opts.include_privileges);
        let older: DumpOptions = serde_json::from_value(serde_json::json!({
            "content": "StructureOnly",
            "layout": "SingleFile",
            "drop_if_exists": false,
            "include_views": true,
            "include_routines": true,
            "include_sequences": true,
            "include_triggers": true,
            "batch_size": 500,
            "schemas": null
        }))
        .unwrap();
        assert!(
            !older.include_privileges,
            "older saved dump settings stay off"
        );
        let at = chrono::Utc::now();
        assert!(!dump_header(DatabaseType::Postgres, "db", at, &opts).contains("privileges"));
        let on = DumpOptions {
            include_privileges: true,
            ..DumpOptions::default()
        };
        assert!(
            dump_header(DatabaseType::Postgres, "db", at, &on)
                .ends_with("-- Include privileges: true\n")
        );
    }

    /// A two-batch dump body framed the way `run_database_dump` frames it,
    /// for exact per-engine asserts of the CREATE DATABASE / transaction
    /// options.
    fn framed(db: DatabaseType, opts: &DumpOptions, defaults: &DatabaseDefaults) -> String {
        let guarded = opts.wraps_in_transaction(db);
        let mut out = script_opening(db, "appdb", opts, defaults);
        out.push_str("CREATE TABLE t (id int);\n");
        out.push_str(&batch_end(db, guarded));
        out.push_str("INSERT INTO t VALUES (1);\n");
        out.push_str(&batch_end(db, guarded));
        out.push_str(&script_closing(db, opts));
        out
    }

    fn opts(create: bool, drop: bool, wrap: bool, content: DumpContent) -> DumpOptions {
        DumpOptions {
            content,
            drop_if_exists: drop,
            create_database: create,
            wrap_in_transaction: wrap,
            ..DumpOptions::default()
        }
    }

    const BOTH: DumpContent = DumpContent::StructureAndData;

    const TDS_CLOSE: &str = "COMMIT TRANSACTION;\nGO\n\
        DECLARE @dump_committed bit;\n\
        SET @dump_committed = 1;\n\
        SET NOEXEC OFF;\n\
        IF @dump_committed IS NULL\n\
        BEGIN\n    IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION;\n    \
        RAISERROR(N'The dump stopped at an error and every change it made was rolled back.', 16, 1);\n\
        END\nGO\n";

    #[test]
    fn new_options_are_off_by_default_and_for_older_saved_settings() {
        let opts = DumpOptions::default();
        assert!(!opts.create_database && !opts.wrap_in_transaction);
        let older: DumpOptions = serde_json::from_value(serde_json::json!({
            "content": "StructureAndData",
            "layout": "SingleFile",
            "drop_if_exists": true,
            "include_views": true,
            "include_routines": true,
            "include_sequences": true,
            "include_triggers": true,
            "batch_size": 500,
            "schemas": null
        }))
        .unwrap();
        assert!(!older.create_database && !older.wrap_in_transaction);
        let on = DumpOptions {
            create_database: true,
            wrap_in_transaction: true,
            ..DumpOptions::default()
        };
        let back: DumpOptions = serde_json::from_str(&serde_json::to_string(&on).unwrap()).unwrap();
        assert_eq!(back, on);
    }

    #[test]
    fn sql_server_frames_every_option_combination() {
        let db = DatabaseType::SqlServer;
        let none = DatabaseDefaults::default();
        assert_eq!(
            framed(db, &opts(false, false, false, BOTH), &none),
            "SET NOCOUNT ON;\nCREATE TABLE t (id int);\nGO\nINSERT INTO t VALUES (1);\nGO\n"
        );
        assert_eq!(
            framed(db, &opts(true, false, false, BOTH), &none),
            "SET NOCOUNT ON;\nUSE [master];\nGO\n\
             IF DB_ID(N'appdb') IS NULL CREATE DATABASE [appdb];\nGO\n\
             USE [appdb];\nGO\n\
             CREATE TABLE t (id int);\nGO\nINSERT INTO t VALUES (1);\nGO\n"
        );
        assert_eq!(
            framed(
                db,
                &opts(true, true, false, BOTH),
                &DatabaseDefaults {
                    charset: None,
                    collation: Some("Latin1_General_100_CI_AS_SC_UTF8".into()),
                }
            ),
            "SET NOCOUNT ON;\nUSE [master];\nGO\n\
             IF DB_ID(N'appdb') IS NOT NULL DROP DATABASE [appdb];\nGO\n\
             IF DB_ID(N'appdb') IS NULL CREATE DATABASE [appdb] COLLATE Latin1_General_100_CI_AS_SC_UTF8;\nGO\n\
             USE [appdb];\nGO\n\
             CREATE TABLE t (id int);\nGO\nINSERT INTO t VALUES (1);\nGO\n"
        );
        assert_eq!(
            framed(db, &opts(false, false, true, BOTH), &none),
            format!(
                "SET NOCOUNT ON;\nSET XACT_ABORT ON;\nBEGIN TRANSACTION;\nGO\n\
                 CREATE TABLE t (id int);\nGO\n{TDS_TRANSACTION_GUARD}\nGO\n\
                 INSERT INTO t VALUES (1);\nGO\n{TDS_TRANSACTION_GUARD}\nGO\n{TDS_CLOSE}"
            )
        );
        // CREATE DATABASE cannot run inside a transaction: it comes first,
        // and the transaction starts inside the new database.
        assert_eq!(
            framed(db, &opts(true, true, true, BOTH), &none),
            format!(
                "SET NOCOUNT ON;\nUSE [master];\nGO\n\
                 IF DB_ID(N'appdb') IS NOT NULL DROP DATABASE [appdb];\nGO\n\
                 IF DB_ID(N'appdb') IS NULL CREATE DATABASE [appdb];\nGO\n\
                 USE [appdb];\nGO\n\
                 SET XACT_ABORT ON;\nBEGIN TRANSACTION;\nGO\n\
                 CREATE TABLE t (id int);\nGO\n{TDS_TRANSACTION_GUARD}\nGO\n\
                 INSERT INTO t VALUES (1);\nGO\n{TDS_TRANSACTION_GUARD}\nGO\n{TDS_CLOSE}"
            )
        );
        // A data-only dump never creates the database (its INSERTs need the
        // tables), but can still be wrapped.
        let data_only = framed(db, &opts(true, true, true, DumpContent::DataOnly), &none);
        assert!(!data_only.contains("CREATE DATABASE"), "{data_only}");
        assert!(data_only.contains("BEGIN TRANSACTION"), "{data_only}");
    }

    const SINGLE_USER: &str = "IF DB_ID(N'appdb') IS NOT NULL ALTER DATABASE [appdb] SET SINGLE_USER WITH ROLLBACK IMMEDIATE;\n";

    fn disconnecting(create: bool, drop: bool, content: DumpContent) -> DumpOptions {
        DumpOptions {
            disconnect_sessions: true,
            ..opts(create, drop, false, content)
        }
    }

    #[test]
    fn sql_server_disconnects_other_sessions_before_dropping_the_database() {
        let db = DatabaseType::SqlServer;
        let none = DatabaseDefaults::default();
        assert_eq!(
            framed(db, &disconnecting(true, true, BOTH), &none),
            format!(
                "SET NOCOUNT ON;\nUSE [master];\nGO\n\
                 {SINGLE_USER}\
                 IF DB_ID(N'appdb') IS NOT NULL DROP DATABASE [appdb];\nGO\n\
                 IF DB_ID(N'appdb') IS NULL CREATE DATABASE [appdb];\nGO\n\
                 USE [appdb];\nGO\n\
                 CREATE TABLE t (id int);\nGO\nINSERT INTO t VALUES (1);\nGO\n"
            )
        );
        // Still in the master batch, ahead of the transaction.
        let wrapped = framed(
            db,
            &DumpOptions {
                wrap_in_transaction: true,
                ..disconnecting(true, true, BOTH)
            },
            &none,
        );
        let single = wrapped.find(SINGLE_USER).expect("single-user line");
        assert!(single > wrapped.find("USE [master];").unwrap(), "{wrapped}");
        assert!(single < wrapped.find("DROP DATABASE").unwrap(), "{wrapped}");
        assert!(
            single < wrapped.find("BEGIN TRANSACTION").unwrap(),
            "{wrapped}"
        );
        // Unticked, or with nothing to drop, it never appears.
        for (o, why) in [
            (opts(true, true, false, BOTH), "option off"),
            (disconnecting(true, false, BOTH), "no drop"),
            (disconnecting(false, true, BOTH), "no CREATE DATABASE"),
            (
                disconnecting(true, true, DumpContent::DataOnly),
                "data only",
            ),
        ] {
            let out = framed(db, &o, &none);
            assert!(!out.contains("SINGLE_USER"), "{why}: {out}");
            assert!(!o.disconnects_sessions(db), "{why}");
        }
        assert!(disconnecting(true, true, BOTH).disconnects_sessions(db));
    }

    #[test]
    fn disconnect_sessions_applies_only_to_sql_server() {
        let none = DatabaseDefaults::default();
        for db in [
            DatabaseType::AzureSqlDatabase,
            DatabaseType::MySql,
            DatabaseType::MariaDb,
            DatabaseType::Postgres,
            DatabaseType::Sqlite,
            DatabaseType::DuckDb,
        ] {
            let o = disconnecting(true, true, BOTH);
            assert!(!o.disconnects_sessions(db), "{db:?}");
            assert!(!disconnect_sessions_supported(db), "{db:?}");
            let out = framed(db, &o, &none);
            assert!(!out.contains("SINGLE_USER"), "{db:?}: {out}");
            assert!(
                !dump_header(db, "appdb", chrono::Utc::now(), &o).contains("Disconnect"),
                "{db:?}"
            );
        }
        assert!(disconnect_sessions_supported(DatabaseType::SqlServer));
        let header = dump_header(
            DatabaseType::SqlServer,
            "appdb",
            chrono::Utc::now(),
            &disconnecting(true, true, BOTH),
        );
        assert!(
            header.ends_with("-- Create database: true\n-- Disconnect other sessions: true\n"),
            "{header}"
        );
    }

    #[test]
    fn disconnect_sessions_is_off_for_older_saved_settings_and_round_trips() {
        assert!(!DumpOptions::default().disconnect_sessions);
        let older: DumpOptions = serde_json::from_value(serde_json::json!({
            "content": "StructureAndData",
            "layout": "SingleFile",
            "drop_if_exists": true,
            "include_views": true,
            "include_routines": true,
            "include_sequences": true,
            "include_triggers": true,
            "batch_size": 500,
            "schemas": null,
            "create_database": true
        }))
        .unwrap();
        assert!(!older.disconnect_sessions);
        let on = disconnecting(true, true, BOTH);
        let back: DumpOptions = serde_json::from_str(&serde_json::to_string(&on).unwrap()).unwrap();
        assert_eq!(back, on);
    }

    /// BEGIN would land in 00_header.sql and COMMIT in 99_epilogue.sql,
    /// which is atomic only if every file runs in order in one session: the
    /// per-object layout is never wrapped, on any engine.
    #[test]
    fn one_file_per_object_is_never_wrapped() {
        let none = DatabaseDefaults::default();
        for (db, content) in [
            (DatabaseType::SqlServer, BOTH),
            (DatabaseType::Postgres, BOTH),
            (DatabaseType::MySql, DumpContent::DataOnly),
        ] {
            let single = opts(false, false, true, content);
            assert!(single.wraps_in_transaction(db), "{db:?}");
            let per_object = DumpOptions {
                layout: DumpLayout::FilePerObject,
                ..single
            };
            assert!(!per_object.wraps_in_transaction(db), "{db:?}");
            let out = framed(db, &per_object, &none);
            assert_eq!(
                out,
                framed(db, &opts(false, false, false, content), &none),
                "{db:?}"
            );
            assert!(
                !dump_header(db, "appdb", chrono::Utc::now(), &per_object).contains("Wrap"),
                "{db:?}"
            );
        }
    }

    /// SQLite and DuckDB dumps open their own session transaction whatever
    /// the wrap option says; the per-object layout keeps it (BEGIN in the
    /// header file, COMMIT in the epilogue), as before.
    #[test]
    fn file_engines_keep_their_own_transaction_in_the_per_object_layout() {
        for db in [DatabaseType::Sqlite, DatabaseType::DuckDb] {
            let per_object = DumpOptions {
                layout: DumpLayout::FilePerObject,
                ..DumpOptions::default()
            };
            let opening = script_opening(db, "appdb", &per_object, &DatabaseDefaults::default());
            assert!(opening.contains("BEGIN TRANSACTION;"), "{db:?}");
            assert_eq!(script_closing(db, &per_object), "COMMIT;\n", "{db:?}");
        }
    }

    #[test]
    fn azure_sql_wraps_but_never_creates_the_database() {
        let db = DatabaseType::AzureSqlDatabase;
        let out = framed(
            db,
            &opts(true, true, true, BOTH),
            &DatabaseDefaults::default(),
        );
        assert!(
            !out.contains("CREATE DATABASE") && !out.contains("USE ["),
            "{out}"
        );
        assert!(
            out.starts_with("SET NOCOUNT ON;\nSET XACT_ABORT ON;\nBEGIN TRANSACTION;\nGO\n"),
            "{out}"
        );
        assert!(out.ends_with(TDS_CLOSE), "{out}");
    }

    #[test]
    fn mysql_frames_every_option_combination() {
        let defaults = DatabaseDefaults {
            charset: Some("utf8mb4".into()),
            collation: Some("utf8mb4_0900_ai_ci".into()),
        };
        let prelude = "SET FOREIGN_KEY_CHECKS=0;\nSET NAMES utf8mb4;\n";
        let body = "CREATE TABLE t (id int);\n\nINSERT INTO t VALUES (1);\n\n";
        let epilogue = "SET FOREIGN_KEY_CHECKS=1;\n";
        for db in [DatabaseType::MySql, DatabaseType::MariaDb] {
            assert_eq!(
                framed(db, &opts(false, false, false, BOTH), &defaults),
                format!("{prelude}{body}{epilogue}")
            );
            assert_eq!(
                framed(db, &opts(true, false, false, BOTH), &defaults),
                format!(
                    "{prelude}CREATE DATABASE IF NOT EXISTS `appdb` DEFAULT CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_ai_ci;\n\
                     USE `appdb`;\n\n{body}{epilogue}"
                )
            );
            assert_eq!(
                framed(
                    db,
                    &opts(true, true, false, BOTH),
                    &DatabaseDefaults::default()
                ),
                format!(
                    "{prelude}DROP DATABASE IF EXISTS `appdb`;\n\
                     CREATE DATABASE IF NOT EXISTS `appdb`;\n\
                     USE `appdb`;\n\n{body}{epilogue}"
                )
            );
            // DDL commits on its own, so a structure dump is never wrapped…
            assert_eq!(
                framed(db, &opts(false, false, true, BOTH), &defaults),
                format!("{prelude}{body}{epilogue}")
            );
            assert_eq!(
                framed(
                    db,
                    &opts(false, false, true, DumpContent::StructureOnly),
                    &defaults
                ),
                format!("{prelude}{body}{epilogue}")
            );
            // …but a data-only one is, and never creates the database.
            assert_eq!(
                framed(
                    db,
                    &opts(true, true, true, DumpContent::DataOnly),
                    &defaults
                ),
                format!("{prelude}START TRANSACTION;\n{body}COMMIT;\n{epilogue}")
            );
        }
        // PlanetScale creates databases outside SQL.
        let planetscale = framed(
            DatabaseType::PlanetScale,
            &opts(true, true, false, BOTH),
            &defaults,
        );
        assert!(!planetscale.contains("CREATE DATABASE"), "{planetscale}");
    }

    #[test]
    fn postgres_wraps_but_never_creates_the_database() {
        let db = DatabaseType::Postgres;
        let prelude = "SET client_encoding = 'UTF8';\nSET session_replication_role = replica;\n";
        let body = "CREATE TABLE t (id int);\n\nINSERT INTO t VALUES (1);\n\n";
        let epilogue = "SET session_replication_role = DEFAULT;\n";
        let none = DatabaseDefaults::default();
        // No `\connect` in a plain SQL script: CREATE DATABASE is ignored.
        assert_eq!(
            framed(db, &opts(true, true, false, BOTH), &none),
            format!("{prelude}{body}{epilogue}")
        );
        for content in [
            DumpContent::StructureAndData,
            DumpContent::StructureOnly,
            DumpContent::DataOnly,
        ] {
            assert_eq!(
                framed(db, &opts(true, true, true, content), &none),
                format!("{prelude}BEGIN;\n{body}COMMIT;\n{epilogue}")
            );
        }
        // CockroachDB restricts schema changes in explicit transactions.
        let cockroach = framed(
            DatabaseType::CockroachDb,
            &opts(false, false, true, BOTH),
            &none,
        );
        assert!(!cockroach.contains("BEGIN;"), "{cockroach}");
    }

    #[test]
    fn file_engines_ignore_both_options_as_they_are_already_one_transaction() {
        for db in [
            DatabaseType::Sqlite,
            DatabaseType::DuckDb,
            DatabaseType::LibSql,
        ] {
            let none = DatabaseDefaults::default();
            let plain = framed(db, &opts(false, false, false, BOTH), &none);
            assert_eq!(framed(db, &opts(true, true, true, BOTH), &none), plain);
            assert_eq!(plain.matches("BEGIN TRANSACTION;").count(), 1, "{plain}");
            assert_eq!(plain.matches("COMMIT;").count(), 1, "{plain}");
        }
    }

    #[test]
    fn header_names_the_options_only_where_they_apply() {
        let at = chrono::Utc::now();
        let on = opts(true, false, true, BOTH);
        let sql = dump_header(DatabaseType::SqlServer, "db", at, &on);
        assert!(
            sql.ends_with("-- Create database: true\n-- Wrap in transaction: true\n"),
            "{sql}"
        );
        let pg = dump_header(DatabaseType::Postgres, "db", at, &on);
        assert!(!pg.contains("Create database"), "{pg}");
        assert!(pg.ends_with("-- Wrap in transaction: true\n"), "{pg}");
        let sqlite = dump_header(DatabaseType::Sqlite, "db", at, &on);
        assert!(!sqlite.contains("Create database") && !sqlite.contains("Wrap"));
        let off = dump_header(DatabaseType::SqlServer, "db", at, &DumpOptions::default());
        assert!(!off.contains("Create database") && !off.contains("Wrap"));
    }

    #[test]
    fn create_database_quotes_the_name_and_drops_unsafe_defaults() {
        let tricky = DatabaseDefaults {
            charset: Some("utf8mb4; DROP DATABASE x".into()),
            collation: Some("x' OR 1".into()),
        };
        let mysql = create_database_script(DatabaseType::MySql, "we`ird", true, true, &tricky);
        assert_eq!(
            mysql,
            "DROP DATABASE IF EXISTS `we``ird`;\nCREATE DATABASE IF NOT EXISTS `we``ird`;\nUSE `we``ird`;\n\n"
        );
        let tds = create_database_script(DatabaseType::SqlServer, "o'b]r", false, false, &tricky);
        assert!(
            tds.contains("IF DB_ID(N'o''b]r') IS NULL CREATE DATABASE [o'b]]r];\n"),
            "{tds}"
        );
        assert!(tds.contains("USE [o'b]]r];\nGO\n"), "{tds}");
        assert_eq!(
            create_database_script(DatabaseType::Postgres, "x", true, true, &tricky),
            ""
        );
    }

    #[test]
    fn guard_batches_guards_go_lines_inside_sql_server_definitions() {
        let body = "CREATE TABLE t (id int);\n\n-- Triggers\nGO\nCREATE TRIGGER tr ON t AFTER INSERT AS SELECT 1;\r\ngo\nSELECT 'GO';";
        let out = guard_batches(DatabaseType::SqlServer, body, true);
        assert_eq!(
            out,
            format!(
                "CREATE TABLE t (id int);\n\n-- Triggers\nGO\n{TDS_TRANSACTION_GUARD}\nGO\nCREATE TRIGGER tr ON t AFTER INSERT AS SELECT 1;\r\ngo\n{TDS_TRANSACTION_GUARD}\ngo\nSELECT 'GO';"
            )
        );
        assert_eq!(guard_batches(DatabaseType::SqlServer, body, false), body);
        assert_eq!(guard_batches(DatabaseType::Postgres, body, true), body);
    }

    #[test]
    fn native_create_database_needs_structure_and_a_plain_pg_file() {
        use DumpContent::*;
        assert!(native_create_database_supported(
            DatabaseType::MySql,
            StructureAndData,
            false
        ));
        assert!(native_create_database_supported(
            DatabaseType::MariaDb,
            StructureOnly,
            false
        ));
        assert!(!native_create_database_supported(
            DatabaseType::MySql,
            DataOnly,
            false
        ));
        assert!(!native_create_database_supported(
            DatabaseType::PlanetScale,
            StructureAndData,
            false
        ));
        assert!(native_create_database_supported(
            DatabaseType::Postgres,
            StructureAndData,
            true
        ));
        assert!(!native_create_database_supported(
            DatabaseType::Postgres,
            StructureAndData,
            false
        ));
        assert!(!native_create_database_supported(
            DatabaseType::SqlServer,
            StructureAndData,
            true
        ));
    }

    #[test]
    fn mysql_trigger_definition_is_wrapped_in_delimiter() {
        let body = "CREATE TRIGGER `t_ai` AFTER INSERT ON `t` FOR EACH ROW\nBEGIN\n  SET @a = 1;\n  SET @b = 2;\nEND;";
        let out = script_definition(DatabaseType::MySql, &ObjectKind::Trigger, body);
        assert_eq!(
            out,
            "DELIMITER $$\nCREATE TRIGGER `t_ai` AFTER INSERT ON `t` FOR EACH ROW\nBEGIN\n  SET @a = 1;\n  SET @b = 2;\nEND$$\nDELIMITER ;\n"
        );
        let script = format!("{out}SELECT 1;");
        let statements =
            sqlly_lang::sqllex::split_statements(&script, sqlly_lang::sqlmodel::Dialect::MySql);
        let texts: Vec<&str> = statements.iter().map(|s| s.text.trim()).collect();
        assert_eq!(texts.len(), 2, "{texts:#?}");
        assert!(texts[0].ends_with("END"), "{texts:#?}");
    }

    /// A routine whose last line is a comment (MySQL keeps the body
    /// verbatim) used to get `$$` appended to that comment line, so the
    /// closing delimiter vanished and the next statement ran into the body.
    #[test]
    fn mysql_definition_ending_in_a_line_comment_keeps_its_delimiter() {
        for (body, comment) in [
            (
                "CREATE PROCEDURE p()\nBEGIN\n  SELECT 1;\nEND -- note",
                "END -- note",
            ),
            (
                "CREATE PROCEDURE p()\nBEGIN\n  SELECT 1;\nEND # note;",
                "END # note",
            ),
        ] {
            let out = script_definition(DatabaseType::MySql, &ObjectKind::StoredProcedure, body);
            assert!(
                out.contains(&format!("{comment}\n$$\nDELIMITER ;\n")),
                "{out}"
            );
            let script = format!("{out}SELECT 1;");
            let statements =
                sqlly_lang::sqllex::split_statements(&script, sqlly_lang::sqlmodel::Dialect::MySql);
            let texts: Vec<&str> = statements.iter().map(|s| s.text.trim()).collect();
            assert_eq!(texts.len(), 2, "{texts:#?}");
            assert!(texts[0].ends_with(comment), "{texts:#?}");
            assert_eq!(texts[1], "SELECT 1");
        }
    }

    #[test]
    fn ends_with_line_comment_respects_dialect_and_strings() {
        assert!(ends_with_line_comment(Dialect::MySql, "SELECT 1 -- x"));
        assert!(ends_with_line_comment(Dialect::MySql, "SELECT 1 # x\n  "));
        assert!(ends_with_line_comment(Dialect::Sqlite, "SELECT 1 -- x"));
        assert!(!ends_with_line_comment(Dialect::Sqlite, "SELECT 1 # x"));
        assert!(!ends_with_line_comment(Dialect::MySql, "SELECT '-- x'"));
        assert!(!ends_with_line_comment(Dialect::MySql, "SELECT 1 /* x */"));
        assert!(!ends_with_line_comment(Dialect::MySql, "-- x\nSELECT 1"));
        assert!(!ends_with_line_comment(Dialect::MySql, ""));
    }

    #[test]
    fn script_definition_leaves_views_and_other_engines_alone() {
        let view = "CREATE OR REPLACE VIEW `v` AS select 1;";
        assert_eq!(
            script_definition(DatabaseType::MySql, &ObjectKind::View, view),
            view
        );
        let func = "CREATE FUNCTION f() RETURNS int AS $$ SELECT 1; $$ LANGUAGE sql;";
        assert_eq!(
            script_definition(DatabaseType::Postgres, &ObjectKind::ScalarFunction, func),
            func
        );
        // A body that already uses `$$` gets a different delimiter.
        let odd = "CREATE PROCEDURE p() BEGIN SELECT '$$'; END";
        let out = script_definition(DatabaseType::MariaDb, &ObjectKind::StoredProcedure, odd);
        assert!(out.starts_with("DELIMITER //\n"), "{out}");
        assert!(out.contains("END//\nDELIMITER ;"), "{out}");
    }

    fn sample_tables() -> Vec<(String, String)> {
        vec![
            ("dbo".into(), "customers".into()),
            ("dbo".into(), "products".into()),
            ("dbo".into(), "orders".into()),
            ("dbo".into(), "order_items".into()),
        ]
    }

    fn fk(from: &str, to: &str) -> ForeignKeyRow {
        let (fs, ft) = from.split_once('.').unwrap();
        let (ts, tt) = to.split_once('.').unwrap();
        ForeignKeyRow {
            constraint_name: format!("fk_{from}_{to}"),
            from_schema: fs.into(),
            from_table: ft.into(),
            from_column: "id".into(),
            to_schema: ts.into(),
            to_table: tt.into(),
            to_column: "id".into(),
        }
    }

    #[test]
    fn orders_tables_by_foreign_keys() {
        let tables = sample_tables();
        let fks = vec![
            fk("dbo.orders", "dbo.customers"),
            fk("dbo.order_items", "dbo.orders"),
            fk("dbo.order_items", "dbo.products"),
        ];
        let order = order_tables(&tables, &fks);
        assert!(order.warnings.is_empty());
        assert_eq!(
            order.order,
            vec![
                "dbo.customers".to_string(),
                "dbo.orders".to_string(),
                "dbo.products".to_string(),
                "dbo.order_items".to_string(),
            ]
        );
    }

    #[test]
    fn cyclic_foreign_keys_warn_and_fall_back() {
        let tables = vec![("dbo".into(), "a".into()), ("dbo".into(), "b".into())];
        let fks = vec![fk("dbo.a", "dbo.b"), fk("dbo.b", "dbo.a")];
        let order = order_tables(&tables, &fks);
        assert_eq!(order.order.len(), 2);
        assert_eq!(order.warnings.len(), 1);
        assert!(order.warnings[0].contains("cycle"));
    }

    #[test]
    fn insert_batch_respects_batch_size() {
        let cols = vec!["id".into()];
        let rows: Vec<Vec<CellValue>> = (0..1250).map(|i| vec![CellValue::I64(i)]).collect();
        let batch = 500;
        let mut statements = Vec::new();
        for chunk in rows.chunks(batch) {
            statements.push(render_insert_batch(
                DatabaseType::Postgres,
                Some("dbo"),
                "t",
                &cols,
                chunk,
            ));
        }
        assert_eq!(statements.len(), 3);
        for stmt in &statements {
            assert!(stmt.starts_with("INSERT INTO"));
            assert!(stmt.ends_with(';'));
        }
        assert_eq!(statements[0].matches("VALUES").count(), 1);
    }

    // Regression: https://github.com/Sequel-Ace/Sequel-Ace/issues/2116 (a
    // LONGTEXT JSON value with quotes was left unescaped in the SQL dump).
    #[test]
    fn mysql_dump_escapes_long_json_text_like_any_string() {
        let json = format!(
            r#"{{"note":"it's \"quoted\"","path":"C:\\tmp","pad":"{}"}}"#,
            "x".repeat(70_000)
        );
        let stmt = render_insert_batch(
            DatabaseType::MySql,
            None,
            "docs",
            &["body".into()],
            &[vec![CellValue::String(json.clone())]],
        );
        let expected = DatabaseType::MySql.string_literal(&json);
        assert!(stmt.contains(&expected));
        assert!(expected.contains(r"it''s"));
        assert!(expected.contains(r"C:\\\\tmp"));
        // Every quote inside the literal is doubled, so the body never closes
        // the string early.
        let inner = &expected[1..expected.len() - 1];
        assert_eq!(inner.replace("''", "").matches('\'').count(), 0);
    }

    #[test]
    fn sql_server_batch_is_clamped_to_1000() {
        let opts = DumpOptions {
            batch_size: 5000,
            ..Default::default()
        };
        assert_eq!(opts.effective_batch_size(DatabaseType::SqlServer), 1000);
        assert_eq!(opts.effective_batch_size(DatabaseType::Postgres), 5000);
    }

    #[test]
    fn literals_match_engine() {
        let s = CellValue::String("O'Brien".into());
        assert_eq!(
            sql_literal_for(DatabaseType::SqlServer, &s),
            DatabaseType::SqlServer.string_literal("O'Brien")
        );
        assert_eq!(
            sql_literal_for(DatabaseType::Postgres, &s),
            DatabaseType::Postgres.string_literal("O'Brien")
        );
        let t = CellValue::Bool(true);
        assert_eq!(sql_literal_for(DatabaseType::SqlServer, &t), "1");
        assert_eq!(sql_literal_for(DatabaseType::Postgres, &t), "TRUE");
        let bytes = CellValue::Bytes(vec![0xDE, 0xAD]);
        assert_eq!(
            sql_literal_for(DatabaseType::SqlServer, &bytes),
            DatabaseType::SqlServer.bytes_literal(&[0xDE, 0xAD])
        );
    }

    #[test]
    fn duckdb_session_wrapping_and_sequence_advance() {
        // No foreign-key pragma exists on DuckDB; the dump still runs as one
        // transaction.
        assert_eq!(
            session_prelude(DatabaseType::DuckDb),
            "BEGIN TRANSACTION;\n"
        );
        assert_eq!(session_epilogue(DatabaseType::DuckDb), "COMMIT;\n");
        assert!(session_prelude(DatabaseType::Sqlite).contains("PRAGMA foreign_keys=OFF"));
        assert_eq!(
            duckdb_sequence_advance_sql(
                DatabaseType::DuckDb,
                "\"main\".\"orders\"",
                "id",
                "main.o'seq"
            ),
            "SELECT nextval('main.o''seq') FROM range((SELECT COALESCE(MAX(\"id\"), 0) FROM \"main\".\"orders\"));"
        );
    }

    #[test]
    fn header_never_contains_host_or_user() {
        let profile = ConnectionProfile::sql_login(
            "secret-user",
            "secret-host.example",
            "sa",
            sqlly_core::SecretRef {
                provider: sqlly_core::SecretProvider::InMemory,
                key: "k".into(),
            },
        );
        let _ = profile;
        let header = dump_header(
            DatabaseType::Postgres,
            "appdb",
            Utc::now(),
            &DumpOptions::default(),
        );
        assert!(!header.contains("secret-host"));
        assert!(!header.contains("secret-user"));
    }

    #[test]
    fn drop_if_exists_precedes_create() {
        let drop = drop_statement(
            DatabaseType::Postgres,
            ObjectKind::Table,
            Some("public"),
            "users",
        );
        assert!(drop.starts_with("DROP TABLE IF EXISTS"));
        assert!(drop.ends_with(';'));
    }
}
