//! What a query of an AI would reach outside the database of its connection:
//! files, addresses and other servers. A person's own queries are not judged
//! here.
//!
//! On DuckDB, where most of this is a function in place of a table, only
//! functions that are known to stay inside may be used. On the other engines
//! the functions that go outside are known by name. Neither looks into views,
//! and neither knows what someone defined themselves.

use super::classify::classify;
use super::side_effects::{MAX_DEPTH, PG_TEXT_QUERIES, arguments, literal, name_of};
use super::statements::{Destination, unit_views};
use crate::query::tokenizer::{Token, TokenKind};
use sqlly_core::{ConnectionKind, ConnectionProfile, DatabaseType};
use sqlly_lang::seclex::View;

/// The switch in the connection's settings, as a refusal names it.
pub const FILES_SWITCH: &str = "AI may read local files through this connection";

/// Refuse a query of an AI that reaches outside its database. The error is for
/// the model and says what the user can do.
pub fn check_ai_stays_inside(profile: &ConnectionProfile, sql: &str) -> Result<(), String> {
    check_ai_sql(profile.database_type, profile.ai_may_read_files, sql)
}

/// The same where only these two are known of the connection.
pub fn check_ai_sql(engine: DatabaseType, files_allowed: bool, sql: &str) -> Result<(), String> {
    judge(engine, files_allowed, &[], sql, MAX_DEPTH)
}

/// Whether DuckDB's own function `name` reads only the files it is given.
pub fn reads_duckdb_files(name: &str) -> bool {
    DUCKDB_FILES.contains(&name.to_ascii_lowercase().as_str())
}

/// The files that DuckDB would open for a statement.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FileReads {
    /// Those that stand in place of a table, each part of the name by itself.
    pub names: Vec<Vec<String>>,
    /// It reads one in another way: with a function, with `COPY`, or under a
    /// name that is not one plain text.
    pub otherwise: bool,
}

impl FileReads {
    pub fn any(&self) -> bool {
        self.otherwise || !self.names.is_empty()
    }
}

/// What `sql` reads from files on DuckDB, as [`check_ai_sql`] sees it.
pub fn duckdb_file_reads(sql: &str) -> FileReads {
    let mut own = Tables {
        files_allowed: false,
        known: &[],
        like_files: None,
        reads: Some(FileReads::default()),
    };
    for unit in unit_views(sql, Destination::Engine(DatabaseType::DuckDb)) {
        for view in &unit.views.views {
            let all = view.tokens();
            if duckdb(&unit.unit.text, &live(&all), &mut own).is_err() {
                own.noted().otherwise = true;
            }
        }
    }
    let mut found = own.reads.unwrap_or_default();
    found.names.sort();
    found.names.dedup();
    found
}

/// Whether DuckDB may take the name of a table for that of a file. `is_text`:
/// it is written as one, in single quotes.
pub fn duckdb_may_be_file(parts: &[String], is_text: bool) -> bool {
    is_text || duckdb_name(&parts.join("."), false).is_err()
}

/// The names in `sql` that only their ending makes files, such as `raw.json`,
/// as schema and table. DuckDB looks for such a table first, so who can ask the
/// database may let them pass with [`check_ai_beside_tables`]. None of more
/// than one statement: an earlier one can change where a name leads.
pub fn tables_named_like_files(profile: &ConnectionProfile, sql: &str) -> Vec<[String; 2]> {
    if profile.database_type.connection_kind() != ConnectionKind::DuckDbFile {
        return Vec::new();
    }
    let units = unit_views(sql, Destination::Engine(profile.database_type));
    let [unit] = units.as_slice() else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for view in &unit.views.views {
        let all = view.tokens();
        let mut own = Tables {
            files_allowed: true,
            known: &[],
            like_files: Some(Vec::new()),
            reads: None,
        };
        // What it refuses is refused again with the found names.
        let _ = duckdb(&unit.unit.text, &live(&all), &mut own);
        found.extend(own.like_files.unwrap_or_default());
    }
    found.sort();
    found.dedup();
    found
}

/// [`check_ai_stays_inside`], where the database has each of the `known` tables.
pub fn check_ai_beside_tables(
    profile: &ConnectionProfile,
    sql: &str,
    known: &[[String; 2]],
) -> Result<(), String> {
    let engine = profile.database_type;
    judge(engine, profile.ai_may_read_files, known, sql, MAX_DEPTH)
}

/// The same for a table that an AI names by itself: DuckDB takes the name of a
/// file for a table.
pub fn check_ai_table_stays_inside(profile: &ConnectionProfile, table: &str) -> Result<(), String> {
    if profile.database_type.connection_kind() == ConnectionKind::PostgresWire {
        let name = table.rsplit('.').next().unwrap_or_default();
        let name = name.trim_matches(|c: char| c == '"' || c.is_whitespace());
        if POSTGRES_VIEWS.contains(&name.to_ascii_uppercase().as_str()) {
            return Err(by_name_refusal(name));
        }
        return Ok(());
    }
    if profile.database_type.connection_kind() != ConnectionKind::DuckDbFile {
        return Ok(());
    }
    let plain: String = table
        .chars()
        .filter(|c| !matches!(c, '"' | '`' | '[' | ']' | '\''))
        .collect();
    duckdb_name(&plain, profile.ai_may_read_files)
}

fn judge(
    engine: DatabaseType,
    files_allowed: bool,
    known: &[[String; 2]],
    sql: &str,
    depth_left: usize,
) -> Result<(), String> {
    let kind = engine.connection_kind();
    if !matches!(
        kind,
        ConnectionKind::DuckDbFile
            | ConnectionKind::ClickHouseHttp
            | ConnectionKind::PostgresWire
            | ConnectionKind::Tds
            | ConnectionKind::DatabricksHttp
            | ConnectionKind::OracleNet
    ) {
        return Ok(());
    }
    for unit in unit_views(sql, Destination::Engine(engine)) {
        for view in &unit.views.views {
            let text = &unit.unit.text;
            let all = view.tokens();
            let tokens = live(&all);
            if kind == ConnectionKind::DuckDbFile {
                let mut own = Tables {
                    files_allowed,
                    known,
                    like_files: None,
                    reads: None,
                };
                duckdb(text, &tokens, &mut own)?;
            } else {
                by_name(engine, text, view, &tokens, depth_left)?;
            }
        }
    }
    Ok(())
}

fn live<'t, 'a>(tokens: &'t [Token<'a>]) -> Vec<&'t Token<'a>> {
    tokens
        .iter()
        .filter(|t| !matches!(t.kind, TokenKind::Whitespace | TokenKind::Comment))
        // Spaces that are no ASCII arrive as symbols. DuckDB skips them.
        .filter(|t| t.text.is_ascii() || !t.text.chars().all(is_wide_space))
        .collect()
}

fn is_wide_space(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\u{2000}'..='\u{200f}' | '\u{feff}')
}

fn is_name(token: &Token<'_>) -> bool {
    matches!(token.kind, TokenKind::Identifier | TokenKind::Keyword)
}

// ── Engines whose functions are known by name ───────────────────────────

const POSTGRES: &[&str] = &[
    "HTTP",
    "HTTP_DELETE",
    "HTTP_GET",
    "HTTP_HEAD",
    "HTTP_PATCH",
    "HTTP_POST",
    "HTTP_PUT",
    "PG_HBA_FILE_RULES",
    "PG_IDENT_FILE_MAPPINGS",
    "PG_LOGDIR_LS",
    "PG_SHOW_ALL_FILE_SETTINGS",
    "PG_STAT_FILE",
];

/// Views over some of them.
const POSTGRES_VIEWS: &[&str] = &[
    "PG_FILE_SETTINGS",
    "PG_HBA_FILE_RULES",
    "PG_IDENT_FILE_MAPPINGS",
];

const POSTGRES_PREFIXES: &[&str] = &["PG_LS_", "PG_READ_"];

const SQL_SERVER: &[&str] = &[
    "DM_OS_ENUMERATE_FILESYSTEM",
    "DM_OS_FILE_EXISTS",
    "FN_DUMP_DBLOG",
    "FN_GET_AUDIT_FILE",
    "FN_GET_AUDIT_FILE_V2",
    "FN_TRACE_GETTABLE",
    "FN_XE_FILE_TARGET_READ_FILE",
];

const CLICKHOUSE: &[&str] = &[
    "ARROWFLIGHT",
    "CATBOOSTEVALUATE",
    "EXECUTABLE",
    "FILE",
    "FILECLUSTER",
    "HIVE",
    "JDBC",
    "MONGODB",
    "MYSQL",
    "ODBC",
    "POSTGRESQL",
    "REDIS",
    "REMOTE",
    "REMOTESECURE",
    "SQLITE",
    "URL",
    "URLCLUSTER",
    "YTSAURUS",
];

/// With their variants, such as `s3Cluster` and `icebergS3`.
const CLICKHOUSE_PREFIXES: &[&str] = &[
    "AZUREBLOBSTORAGE",
    "COSN",
    "DELTALAKE",
    "GCS",
    "HDFS",
    "HUDI",
    "ICEBERG",
    "OSS",
    "PAIMON",
    "S3",
];

/// Packages of Oracle that run a query given as a text, and their functions
/// that take one.
const ORACLE_TEXT_PACKAGES: &[&str] = &["DBMS_XMLGEN", "DBMS_XMLQUERY"];
const ORACLE_TEXT_QUERIES: &[&str] = &["GETXML", "GETXMLTYPE", "NEWCONTEXT"];

const DATABRICKS: &[&str] = &[
    "CLOUD_FILES",
    "READ_FILES",
    "READ_KAFKA",
    "READ_KINESIS",
    "READ_PUBSUB",
    "READ_PULSAR",
    "READ_STATESTORE",
    "READ_STATE_METADATA",
];

/// Databricks reads `` csv.`/a/path` `` as a table.
const DATABRICKS_FORMATS: &[&str] = &[
    "AVRO",
    "BINARYFILE",
    "CSV",
    "DELTA",
    "ICEBERG",
    "JSON",
    "ORC",
    "PARQUET",
    "TEXT",
    "XML",
];

fn goes_outside(kind: ConnectionKind, name: &str) -> bool {
    let (names, prefixes): (&[&str], &[&str]) = match kind {
        ConnectionKind::PostgresWire => (POSTGRES, POSTGRES_PREFIXES),
        ConnectionKind::Tds => (SQL_SERVER, &[]),
        ConnectionKind::ClickHouseHttp => (CLICKHOUSE, CLICKHOUSE_PREFIXES),
        ConnectionKind::DatabricksHttp => (DATABRICKS, &[]),
        _ => (&[], &[]),
    };
    names.contains(&name) || prefixes.iter().any(|prefix| name.starts_with(prefix))
}

/// Whether an argument is nothing but `dbms_xmlgen.newcontext(…)`.
fn is_new_context(arg: &[&Token<'_>]) -> bool {
    let Some(at) = arg.iter().position(|own| own.text == "(") else {
        return false;
    };
    if !arg[..at].iter().all(|own| is_name(own) || own.text == ".") {
        return false;
    }
    let names: Vec<String> = arg[..at]
        .iter()
        .filter(|own| own.text != ".")
        .map(|own| name_of(own.text))
        .collect();
    let [.., package, function] = names.as_slice() else {
        return false;
    };
    let mut depth = 0_usize;
    let end = arg[at..].iter().position(|own| {
        match own.text {
            "(" => depth += 1,
            ")" => depth -= 1,
            _ => {}
        }
        depth == 0
    });
    ORACLE_TEXT_PACKAGES.contains(&package.as_str())
        && function == "NEWCONTEXT"
        && end.is_some_and(|end| at + end + 1 == arg.len())
}

fn by_name_refusal(what: &str) -> String {
    format!(
        "refused: `{what}` reads files, an address or another server, and AI may not use it here. \
         Read a table of this database instead"
    )
}

fn by_name(
    engine: DatabaseType,
    text: &str,
    view: &View,
    tokens: &[&Token<'_>],
    depth_left: usize,
) -> Result<(), String> {
    let kind = engine.connection_kind();
    let refused = |what: &str| Err(by_name_refusal(what));
    for (at, token) in tokens.iter().enumerate() {
        if !is_name(token) {
            continue;
        }
        let mut name = name_of(token.text);
        if kind == ConnectionKind::DatabricksHttp
            && token.text.starts_with('[')
            && token.text.contains('/')
            && at >= 2
            && tokens[at - 1].text == "."
            && DATABRICKS_FORMATS.contains(&name_of(tokens[at - 2].text).as_str())
        {
            return refused(&format!("{}.`…`", tokens[at - 2].text));
        }
        if kind == ConnectionKind::PostgresWire && POSTGRES_VIEWS.contains(&name.as_str()) {
            return refused(&name.to_lowercase());
        }
        let mut call = &tokens[at + 1..];
        if kind == ConnectionKind::OracleNet {
            // `getxml@link.example(…)`, whose first part can be one word.
            let link =
                |own: &&&Token<'_>| own.text.starts_with('@') || is_name(own) || own.text == ".";
            if let Some(end) = name.find('@').filter(|end| *end > 0) {
                name.truncate(end);
                call = &call[call.iter().take_while(link).count()..];
            } else if call.first().is_some_and(|next| next.text.starts_with('@')) {
                call = &call[call.iter().take_while(link).count()..];
            }
        }
        if call.first().is_none_or(|next| next.text != "(") {
            continue;
        }
        if goes_outside(kind, &name) {
            return refused(&view.shadow[token.start..token.end].replace(['[', ']'], ""));
        }
        // The server runs the query that these get as a text.
        let runs = match kind {
            ConnectionKind::PostgresWire => PG_TEXT_QUERIES
                .iter()
                .find(|(own, _)| *own == name)
                .map(|(_, positions)| *positions),
            ConnectionKind::OracleNet
                if at >= 2
                    && tokens[at - 1].text == "."
                    && ORACLE_TEXT_PACKAGES.contains(&name_of(tokens[at - 2].text).as_str())
                    && ORACLE_TEXT_QUERIES.contains(&name.as_str()) =>
            {
                Some(&[0][..])
            }
            _ => None,
        };
        if let Some(positions) = runs {
            let args = arguments(call).unwrap_or_default();
            for query in positions.iter().filter_map(|at| args.get(*at)) {
                match literal(text, query) {
                    Some(query) if depth_left > 0 => {
                        // Written out, the connection would check it itself.
                        if kind == ConnectionKind::OracleNet
                            && !classify(&query, Destination::Engine(engine), 0).select_only
                        {
                            return Err(format!(
                                "refused: the query that `{}` runs does more than read tables",
                                name.to_lowercase()
                            ));
                        }
                        judge(engine, false, &[], &query, depth_left - 1)?
                    }
                    // `crosstab(sql, 3)`: a count of columns.
                    None if matches!(query.as_slice(), [own] if own.kind == TokenKind::Number) => {}
                    // Its own text is checked where it stands.
                    None if kind == ConnectionKind::OracleNet && is_new_context(query) => {}
                    None if kind == ConnectionKind::OracleNet => {
                        return Err(format!(
                            "refused: `{}` runs a query that is put together while it runs, and \
                             SQLLY can check only one that is written as one plain text. To count \
                             the rows of many tables, read num_rows in user_tables, or count each \
                             table and join the results with UNION ALL",
                            name.to_lowercase()
                        ));
                    }
                    _ => {
                        return Err(format!(
                            "refused: `{}` runs a query of its own, and SQLLY can check that only \
                             if it is one plain text in single quotes",
                            name.to_lowercase()
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

// ── DuckDB ──────────────────────────────────────────────────────────────

/// Functions in place of a table that read only their arguments or the
/// database's own catalog.
const DUCKDB_INSIDE: &[&str] = &[
    "generate_series",
    "generate_subscripts",
    "icu_calendar_names",
    "json_each",
    "json_tree",
    "pg_timezone_names",
    "range",
    "repeat",
    "repeat_row",
    "summary",
    "test_all_types",
    "unnest",
];

/// `duckdb_tables()`, `pragma_table_info('t')`.
const DUCKDB_INSIDE_PREFIXES: &[&str] = &["duckdb_", "pragma_"];

/// Of those, the ones that say more than the catalog.
const DUCKDB_NOT_INSIDE: &[&str] = &["duckdb_log", "duckdb_secret"];

/// What reads a file that its first argument names. Allowed with the switch,
/// if that is a file on this computer.
const DUCKDB_FILES: &[&str] = &[
    "glob",
    "parquet_bloom_probe",
    "parquet_file_metadata",
    "parquet_kv_metadata",
    "parquet_metadata",
    "parquet_scan",
    "parquet_schema",
    "read_blob",
    "read_csv",
    "read_csv_auto",
    "read_json",
    "read_json_auto",
    "read_json_objects",
    "read_json_objects_auto",
    "read_ndjson",
    "read_ndjson_auto",
    "read_ndjson_objects",
    "read_parquet",
    "read_text",
    "sniff_csv",
];

/// Endings with which DuckDB takes a name for a file.
const FILE_ENDINGS: &[&str] = &[
    "arrow", "avro", "csv", "fgb", "geojson", "geojsonl", "gpkg", "gz", "json", "jsonl", "ndjson",
    "parquet", "shp", "tsv", "vortex", "xls", "xlsx", "zst",
];

/// Files that are databases. The switch does not open them.
const DATABASE_ENDINGS: &[&str] = &["db", "db3", "ddb", "duckdb", "sqlite", "sqlite3"];

/// Functions in whose brackets `FROM` is no clause: `extract(year FROM d)`.
const FROM_IN_BRACKETS: &[&str] = &["EXTRACT", "OVERLAY", "SUBSTRING", "TRIM"];

/// Words that end the list of tables.
const AFTER_TABLES: &[&str] = &[
    "EXCEPT",
    "GROUP",
    "HAVING",
    "INTERSECT",
    "LIMIT",
    "OFFSET",
    "ORDER",
    "QUALIFY",
    "RETURNING",
    "SELECT",
    "SET",
    "UNION",
    "VALUES",
    "WHERE",
    "WINDOW",
];

/// Words that can stand where a table can, and are none.
const NO_TABLE: &[&str] = &["FROM", "LATERAL", "SELECT", "VALUES", "WITH"];

fn web_or_other(what: &str) -> String {
    format!(
        "refused: `{what}` is not a file on this computer that AI may read. Web addresses, network \
         folders and other databases stay closed to AI, whatever the connection's settings say. \
         Write the path of a local file as one plain text in single quotes"
    )
}

fn needs_the_switch(what: &str) -> String {
    format!(
        "refused: `{what}` would read a file, and AI may not read files on this connection. Use the \
         tables of the database. If the user wants this, they can edit the connection in SQLLY and \
         turn on \"{FILES_SWITCH}\" under Safety. No tool can do that for them. If it is \
         a table and not a file, write its name without the schema"
    )
}

/// Whether `path` is a file on this computer, going by its text alone: to look
/// at one on a network would already contact another computer.
fn is_local(path: &str) -> bool {
    let path = path.trim();
    let slash = |c: char| matches!(c, '/' | '\\');
    let mut start = path.chars();
    let on_network =
        start.next().is_some_and(slash) && start.next().is_some_and(|c| slash(c) || c == '?');
    let lower = path.to_ascii_lowercase();
    // Devices are not files either: reading one can hang the program.
    let device = lower.starts_with("/dev/") || lower.starts_with("/proc/");
    !on_network && !device && !path.contains("://") && !path.chars().any(char::is_control)
}

/// Whether `name` ends in one of `own`, or does so before a `?`, which starts
/// the options of an address and also stands for any letter.
fn ends_in(name: &str, own: &[&str]) -> bool {
    let cuts = name.match_indices('?').map(|(at, _)| at);
    cuts.chain([name.len()]).any(|cut| {
        name[..cut]
            .rsplit_once('.')
            .is_some_and(|(_, end)| own.contains(&end.trim().to_ascii_lowercase().as_str()))
    })
}

/// Judge a name in place of a table: DuckDB opens the file of that name if it
/// has no such table, and puts `a.csv` together from a schema and a table.
fn duckdb_name(name: &str, files_allowed: bool) -> Result<(), String> {
    let is_file = name.contains(['/', '\\'])
        || ends_in(name, FILE_ENDINGS)
        || ends_in(name, DATABASE_ENDINGS);
    if !is_file {
        return Ok(());
    }
    duckdb_path(name, files_allowed)
}

fn duckdb_path(path: &str, files_allowed: bool) -> Result<(), String> {
    if !is_local(path) || ends_in(path, DATABASE_ENDINGS) {
        return Err(web_or_other(path));
    }
    if files_allowed {
        Ok(())
    } else {
        Err(needs_the_switch(path))
    }
}

/// Judge the call of a function that reads a file. Every argument without a
/// name has to be one plain text, so that nothing is put together. Brackets of
/// a list are blank in the reading, so `['a', 'b']` arrives as two.
fn duckdb_file_call(
    text: &str,
    name: &str,
    call: &[&Token<'_>],
    files_allowed: bool,
) -> Result<(), String> {
    let Some(args) = arguments(call) else {
        return Err(web_or_other(name));
    };
    // The commas in `columns = {'a': 'INT', 'b': 'INT'}` part no arguments.
    let mut open = 0usize;
    let mut whole: Vec<Vec<&Token<'_>>> = Vec::new();
    for arg in args {
        let inside = open > 0;
        for own in &arg {
            match own.text {
                "{" => open += 1,
                "}" => open = open.saturating_sub(1),
                _ => {}
            }
        }
        match whole.last_mut().filter(|_| inside) {
            Some(last) => last.extend(arg),
            None => whole.push(arg),
        }
    }
    for (at, arg) in whole.iter().enumerate() {
        let named = at > 0
            && arg.first().is_some_and(|own| is_name(own))
            && arg.get(1).is_some_and(|own| matches!(own.text, "=" | ":"));
        if !named {
            let path = match arg.as_slice() {
                [own] => plain_text(text, own),
                _ => None,
            };
            duckdb_path(&path.ok_or_else(|| web_or_other(name))?, true)?;
            continue;
        }
        for own in arg
            .iter()
            .filter(|own| own.kind == TokenKind::StringLiteral)
        {
            if text[own.start..own.end].contains("://") {
                return Err(web_or_other(name));
            }
        }
    }
    // Last, so that nobody turns it on for what it does not open.
    if files_allowed {
        Ok(())
    } else {
        Err(needs_the_switch(name))
    }
}

/// The content of `'…'`, and of no other way to write a text.
fn plain_text(text: &str, token: &Token<'_>) -> Option<String> {
    if !text[token.start..].starts_with('\'') {
        return None;
    }
    literal(text, &[token])
}

/// One pair of brackets, or the statement around them all.
#[derive(Default)]
struct Level {
    /// The word before the bracket.
    after: String,
    selects: bool,
    /// Inside a list of tables, where a comma leads to the next one.
    in_tables: bool,
    /// A table comes next.
    table_next: bool,
    /// In `PIVOT t ON a USING sum(b)`, where `USING` names no table.
    pivots: bool,
}

/// What is known of the tables that a statement names.
struct Tables<'k> {
    files_allowed: bool,
    /// Those that the database has, though their name reads like a file's.
    known: &'k [[String; 2]],
    /// Collects the names that need that, instead of refusing them.
    like_files: Option<Vec<[String; 2]>>,
    /// Collects the files, and refuses nothing.
    reads: Option<FileReads>,
}

impl Tables<'_> {
    fn noted(&mut self) -> &mut FileReads {
        self.reads.get_or_insert_default()
    }

    /// What reads a file in place of a table or anywhere else, unless `judged`
    /// lets it pass.
    fn otherwise(&mut self, judged: Result<(), String>) -> Result<(), String> {
        if self.reads.is_none() {
            return judged;
        }
        self.noted().otherwise |= judged.is_err();
        Ok(())
    }

    /// A text in place of a table.
    fn text(&mut self, path: Option<String>) -> Result<(), String> {
        match (path, &mut self.reads) {
            (Some(path), Some(found)) => found.names.push(vec![path]),
            (None, Some(found)) => found.otherwise = true,
            (path, None) => {
                let path = path.ok_or_else(|| web_or_other("this text"))?;
                duckdb_path(&path, self.files_allowed)?;
            }
        }
        Ok(())
    }

    fn check(&mut self, parts: &[String]) -> Result<(), String> {
        if let Some(found) = &mut self.reads {
            if duckdb_may_be_file(parts, false) {
                found.names.push(parts.to_vec());
            }
            return Ok(());
        }
        if let [schema, table] = parts
            && !schema.contains(NOT_IN_A_NAME)
            && !table.contains(NOT_IN_A_NAME)
        {
            let is = |own: &[String; 2]| {
                own[0].eq_ignore_ascii_case(schema) && own[1].eq_ignore_ascii_case(table)
            };
            if self.known.iter().any(is) {
                return Ok(());
            }
            if let Some(found) = &mut self.like_files {
                if duckdb_name(&parts.join("."), false).is_err() {
                    found.push([schema.clone(), table.clone()]);
                }
                return Ok(());
            }
        }
        duckdb_name(&parts.join("."), self.files_allowed)
    }
}

/// What only a path or an address has.
const NOT_IN_A_NAME: [char; 6] = ['/', '\\', '.', ':', '?', '*'];

/// Judge a statement that writes files or opens something else: another
/// database, or an extension. Such a one can be in a write that the user has
/// approved for a whole session.
fn duckdb_leaves(text: &str, tokens: &[&Token<'_>], files_allowed: bool) -> Result<(), String> {
    let is = |at: usize, word: &str| {
        tokens
            .get(at)
            .is_some_and(|own| own.text.eq_ignore_ascii_case(word))
    };
    // `EXPLAIN ANALYZE COPY …` runs it, and so does `PREPARE a AS COPY …` later.
    let mut start = 0;
    loop {
        if is(start, "EXPLAIN") || is(start, "ANALYZE") {
            start += 1;
        } else if start > 0 && is(start, "(") {
            // The options of `EXPLAIN`.
            let Some(end) = (start..tokens.len()).find(|at| is(*at, ")")) else {
                return Ok(());
            };
            start = end + 1;
        } else if is(start, "PREPARE") {
            let Some(own) = (start..tokens.len()).find(|at| is(*at, "AS")) else {
                return Ok(());
            };
            start = own + 1;
        } else {
            break;
        }
    }
    let Some(first) = tokens.get(start).filter(|own| is_name(own)) else {
        return Ok(());
    };
    let word = first.text.to_ascii_uppercase();
    match word.as_str() {
        "FORCE" if !is(start + 1, "INSTALL") => Ok(()),
        "ATTACH" | "FORCE" | "INSTALL" | "LOAD" => Err(format!(
            "refused: {word} opens another database or an extension, and AI may not do that, \
             whatever the connection's settings say. The user can put it into the connection's \
             startup SQL"
        )),
        "UPDATE"
            if is(start + 1, "EXTENSIONS")
                && (tokens.len() == start + 2 || is(start + 2, "(")) =>
        {
            Err("refused: AI may not change the extensions of this database".into())
        }
        "COPY" => {
            // Between databases that are already open.
            if is(start + 1, "FROM") && is(start + 2, "DATABASE") {
                return Ok(());
            }
            let mut open = 0usize;
            for (at, token) in tokens.iter().enumerate().skip(start + 1) {
                match token.text {
                    "(" => open += 1,
                    ")" => open = open.saturating_sub(1),
                    _ if open == 0 && (is(at, "TO") || is(at, "FROM")) => {
                        return duckdb_target(text, tokens.get(at + 1), "COPY", files_allowed);
                    }
                    _ => {}
                }
            }
            Ok(())
        }
        "IMPORT" if is(start + 1, "DATABASE") => Err(
            "refused: IMPORT DATABASE runs the statements of a script that SQLLY has not read, and \
             AI may not do that. The user can run it"
                .into(),
        ),
        "EXPORT" if is(start + 1, "DATABASE") => {
            let to = (start + 2..tokens.len()).find(|at| is(*at, "TO"));
            let at = to.unwrap_or(start + 1) + 1;
            duckdb_target(text, tokens.get(at), &word, files_allowed)
        }
        _ => Ok(()),
    }
}

/// The file that a statement writes or reads. A bare word there is the name of
/// a file, too, and `stdout` is not one.
fn duckdb_target(
    text: &str,
    target: Option<&&Token<'_>>,
    word: &str,
    files_allowed: bool,
) -> Result<(), String> {
    let path = target.and_then(|own| plain_text(text, own));
    duckdb_path(&path.ok_or_else(|| web_or_other(word))?, files_allowed)
}

fn duckdb(text: &str, tokens: &[&Token<'_>], own: &mut Tables<'_>) -> Result<(), String> {
    let files_allowed = own.files_allowed;
    for statement in tokens.split(|token| token.text == ";") {
        let left = duckdb_leaves(text, statement, files_allowed);
        // `ATTACH` and `LOAD` read no file into a result.
        let copies = |own: &&Token<'_>| {
            let word = |word: &str| own.text.eq_ignore_ascii_case(word);
            word("COPY") || word("IMPORT") || word("EXPORT")
        };
        if own.reads.is_none() || statement.iter().any(copies) {
            own.otherwise(left)?;
        }
    }
    let at_word = |at: usize, word: &str| {
        tokens
            .get(at)
            .is_some_and(|own| own.text.eq_ignore_ascii_case(word))
    };
    let mut levels = vec![Level::default()];
    let mut at = 0;
    while let Some(token) = tokens.get(at).copied() {
        let before = at.checked_sub(1);
        if levels.is_empty() {
            levels.push(Level::default());
        }
        let last = levels.len() - 1;
        let level = &mut levels[last];
        if token.kind == TokenKind::StringLiteral {
            if std::mem::take(&mut level.table_next) {
                if is_prefix_alias(tokens, at + 1) {
                    level.table_next = true;
                    at += 2;
                    continue;
                }
                own.text(plain_text(text, token))?;
            }
            at += 1;
            continue;
        }
        let quoted = token.text.starts_with('[');
        let word = if quoted || !is_name(token) {
            String::new()
        } else {
            token.text.to_ascii_uppercase()
        };
        if level.table_next
            && !NO_TABLE.contains(&word.as_str())
            && !reads_next(tokens, at, &word)
            && let Some((first, mut next)) = whole_word(text, tokens, at)
        {
            if is_prefix_alias(tokens, next) {
                at = next + 1;
                continue;
            }
            level.table_next = false;
            let mut parts = vec![first];
            while at_word(next, ".")
                && let Some((part, after)) = whole_word(text, tokens, next + 1)
            {
                parts.push(part);
                next = after;
            }
            if at_word(next, "(") {
                own.otherwise(duckdb_table_function(
                    text,
                    &parts,
                    &tokens[next..],
                    files_allowed,
                ))?;
            } else {
                own.check(&parts)?;
            }
            at = next;
            continue;
        }
        if !is_name(token) {
            match token.text {
                "(" => {
                    let after = before
                        .filter(|own| is_name(tokens[*own]))
                        .map(|own| name_of(tokens[own].text))
                        .unwrap_or_default();
                    let tables = std::mem::take(&mut level.table_next);
                    levels.push(Level {
                        after,
                        in_tables: tables,
                        table_next: tables,
                        ..Level::default()
                    });
                }
                ")" => {
                    levels.pop();
                }
                "," => level.table_next = level.in_tables,
                ";" => {
                    levels = vec![Level::default()];
                }
                _ => level.table_next = false,
            }
            at += 1;
            continue;
        }

        // Not in place of a table, but some versions take it there, too.
        if at_word(at + 1, "(") {
            let name = name_of(token.text).to_lowercase();
            // `a GLOB ('b*')` compares.
            if DUCKDB_FILES.contains(&name.as_str()) && name != "glob" {
                own.otherwise(duckdb_file_call(
                    text,
                    &name,
                    &tokens[at + 1..],
                    files_allowed,
                ))?;
            }
            if name == "getenv" && own.reads.is_none() {
                return Err(
                    "refused: `getenv` reads the settings of this computer, and AI may \
                            not use it"
                        .into(),
                );
            }
        }
        let after_dot = before.is_some_and(|own| tokens[own].text == ".");
        if quoted || after_dot {
            at += 1;
            continue;
        }
        match word.as_str() {
            "FROM" => {
                let compares = at >= 2
                    && at_word(at - 1, "DISTINCT")
                    && (at_word(at - 2, "IS") || at_word(at - 2, "NOT"));
                let is_clause = level.selects || !FROM_IN_BRACKETS.contains(&level.after.as_str());
                if !compares && is_clause {
                    level.in_tables = true;
                    level.table_next = true;
                }
            }
            "JOIN" => {
                level.in_tables = true;
                level.table_next = true;
            }
            // `DELETE FROM a USING b`, not `JOIN b USING (id)` and not
            // `PIVOT a ON b USING sum(c)`.
            "USING" => {
                let columns = at_word(at + 1, "(")
                    && tokens
                        .get(at + 2)
                        .is_none_or(|own| own.kind != TokenKind::StringLiteral);
                level.table_next = !level.pivots && !columns;
            }
            // `FROM (WITH a(x) AS (…), b(y) AS (…) SELECT …)`
            "WITH" => {
                level.in_tables = false;
                level.table_next = false;
            }
            _ => {
                if reads_next(tokens, at, &word) {
                    // `FROM a PIVOT (…)` names its table before.
                    let after_table = level.in_tables && !level.table_next;
                    if !after_table {
                        level.in_tables = false;
                        level.pivots |= word.contains("PIVOT");
                    }
                    level.table_next = !(after_table && at_word(at + 1, "("));
                } else if AFTER_TABLES.contains(&word.as_str()) {
                    level.selects |= word == "SELECT";
                    level.in_tables = false;
                    level.table_next = false;
                }
            }
        }
        at += 1;
    }
    Ok(())
}

/// Whether `word` is one that takes a table without `FROM`: `SUMMARIZE t`,
/// `PIVOT t ON a`, `TABLE t`.
fn reads_next(tokens: &[&Token<'_>], at: usize, word: &str) -> bool {
    if matches!(
        word,
        "CALL" | "DESCRIBE" | "PIVOT" | "PIVOT_LONGER" | "PIVOT_WIDER" | "SUMMARIZE" | "UNPIVOT"
    ) {
        // Not a column of that name.
        return tokens.get(at + 1).is_some_and(|next| {
            is_name(next) || next.kind == TokenKind::StringLiteral || next.text == "("
        });
    }
    // `CREATE TABLE t (a int)` and `ORDER BY a DESC` name nothing to read.
    matches!(word, "DESC" | "SHOW" | "TABLE")
        && at.checked_sub(1).is_none_or(|before| {
            [
                ";",
                "(",
                "ALL",
                "ANALYZE",
                ")",
                "AS",
                "DESC",
                "DESCRIBE",
                "DISTINCT",
                "EXCEPT",
                "EXPLAIN",
                "INTERSECT",
                "NAME",
                "SHOW",
                "SUMMARIZE",
                "UNION",
            ]
            .iter()
            .any(|own| tokens[before].text.eq_ignore_ascii_case(own))
        })
}

/// DuckDB also takes the other name of a table before it: `FROM a : orders`.
fn is_prefix_alias(tokens: &[&Token<'_>], at: usize) -> bool {
    let colon = |at: usize| tokens.get(at).is_some_and(|own| own.text == ":");
    colon(at) && !colon(at + 1)
}

/// The part of a name at `at` as it is written, without its quotes, and where
/// the next token is. The tokenizer cuts `données` into three.
fn whole_word(text: &str, tokens: &[&Token<'_>], at: usize) -> Option<(String, usize)> {
    let first = tokens.get(at)?;
    if first.text.starts_with('[') {
        let own = &text[first.start..first.end];
        let bare = own.strip_prefix('"').and_then(|own| own.strip_suffix('"'));
        return Some((bare.unwrap_or(own).replace("\"\"", "\""), at + 1));
    }
    let piece = |own: &Token<'_>| {
        own.kind == TokenKind::Number
            || !own.text.is_ascii()
            || is_name(own) && !own.text.starts_with('[')
    };
    if !piece(first) {
        return None;
    }
    let mut next = at + 1;
    while let Some(own) = tokens.get(next)
        && own.start == tokens[next - 1].end
        && piece(own)
    {
        next += 1;
    }
    Some((text[first.start..tokens[next - 1].end].to_string(), next))
}

fn duckdb_table_function(
    text: &str,
    parts: &[String],
    call: &[&Token<'_>],
    files_allowed: bool,
) -> Result<(), String> {
    let Some((name, schemas)) = parts.split_last() else {
        return Ok(());
    };
    let name = name.to_lowercase();
    let is_own = schemas.iter().all(|own| {
        matches!(
            own.to_lowercase().as_str(),
            "main" | "pg_catalog" | "system"
        )
    });
    if is_own && DUCKDB_FILES.contains(&name.as_str()) {
        return duckdb_file_call(text, &name, call, files_allowed);
    }
    let known = DUCKDB_INSIDE.contains(&name.as_str())
        || DUCKDB_INSIDE_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
            && !DUCKDB_NOT_INSIDE
                .iter()
                .any(|prefix| name.starts_with(prefix));
    if is_own && known {
        return Ok(());
    }
    Err(format!(
        "refused: AI may use only table functions that are known to stay inside the database, and \
         `{}` is not one of them. Read a table instead. If the user wants AI to read files, they \
         can edit the connection in SQLLY and turn on \"{FILES_SWITCH}\" under Safety, which opens \
         DuckDB's own functions for CSV, JSON, Parquet and text files",
        parts.join(".")
    ))
}

#[cfg(test)]
mod tests;
