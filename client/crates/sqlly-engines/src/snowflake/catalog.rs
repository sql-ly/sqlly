//! The explorer's and autocomplete's questions, answered with `SHOW`.
//!
//! `SHOW` needs no warehouse, so browsing never starts billed compute. Its
//! output cannot be filtered or joined on the server without one, so that
//! happens here. Columns are read by name: Snowflake adds new ones.

use std::collections::HashSet;

use futures::StreamExt;
use serde_json::Value;
use sqlly_core::{CellValue, MaterializedResultSet, StudioResult};
use sqlly_intel::metadata::snowflake_dialect::{
    CatalogRequest, get_ddl_sql, snowflake_ident, snowflake_string,
};

use super::decode::ColumnType;
use super::{Collected, SnowflakeClient, collect, result_column};

/// Snowflake returns at most this many rows from one `SHOW`.
const SHOW_LIMIT: usize = 10_000;

/// Concurrent schema fetches when `AllColumns` fans out across schemas.
const SCHEMA_SCAN_CONCURRENCY: usize = 4;

/// Maximum schemas scanned by `AllColumns` when no active schema is set,
/// so enterprise databases with hundreds of schemas do not stall autocomplete.
const MAX_ALL_COLUMNS_SCHEMAS: usize = 32;

type Row = Vec<CellValue>;

/// The output of one or more `SHOW` commands of the same kind.
#[derive(Default)]
struct Listing {
    columns: Vec<ColumnType>,
    rows: Vec<Vec<Value>>,
}

impl From<Collected> for Listing {
    fn from(set: Collected) -> Self {
        Self {
            columns: set.columns,
            rows: set.rows,
        }
    }
}

impl Listing {
    fn items(&self) -> impl Iterator<Item = Item<'_>> {
        self.rows.iter().map(|row| Item {
            columns: &self.columns,
            row,
        })
    }

    /// Append another listing, skipping objects already present: a page may
    /// repeat the object the page before it ended with.
    fn extend(&mut self, more: Listing) {
        if self.columns.is_empty() {
            *self = more;
            return;
        }
        let key = |item: &Item<'_>| (item.text("schema_name"), item.text("name"));
        let seen: HashSet<_> = self.items().map(|i| key(&i)).collect();
        let fresh: Vec<bool> = more
            .items()
            .map(|i| key(&i).1.is_none() || !seen.contains(&key(&i)))
            .collect();
        self.rows.extend(
            more.rows
                .into_iter()
                .zip(fresh)
                .filter_map(|(row, fresh)| fresh.then_some(row)),
        );
    }
}

#[derive(Clone, Copy)]
struct Item<'a> {
    columns: &'a [ColumnType],
    row: &'a [Value],
}

impl Item<'_> {
    /// The value of a column, or `None` when it is absent, null or empty.
    fn text(&self, name: &str) -> Option<String> {
        let at = self.columns.iter().position(|c| {
            c.name
                .as_deref()
                .is_some_and(|n| n.eq_ignore_ascii_case(name))
        })?;
        let text = match self.columns[at].decode(self.row.get(at)?) {
            CellValue::String(text) => text,
            CellValue::I64(n) => n.to_string(),
            CellValue::F64(n) => n.to_string(),
            CellValue::Bool(b) => b.to_string(),
            CellValue::Null | CellValue::Bytes(_) => return None,
        };
        (!text.is_empty()).then_some(text)
    }

    fn cell(&self, name: &str) -> CellValue {
        self.text(name).map_or(CellValue::Null, CellValue::String)
    }

    fn number(&self, name: &str) -> CellValue {
        match self.text(name).and_then(|t| t.parse().ok()) {
            Some(n) => CellValue::I64(n),
            None => CellValue::Null,
        }
    }

    fn is(&self, name: &str, value: &str) -> bool {
        self.text(name).as_deref() == Some(value)
    }

    fn yes(&self, name: &str) -> bool {
        self.text(name)
            .is_some_and(|t| matches!(t.to_ascii_uppercase().as_str(), "Y" | "YES" | "TRUE"))
    }

    /// The type of a `SHOW COLUMNS` row, which arrives as JSON.
    fn column_type(&self) -> ColumnType {
        self.text("data_type")
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default()
    }

    fn nullable(&self, kind: &ColumnType) -> CellValue {
        match kind.nullable {
            Some(nullable) => CellValue::Bool(nullable),
            None => CellValue::Bool(!self.is("null?", "NOT_NULL")),
        }
    }

    fn computed(&self) -> CellValue {
        CellValue::Bool(self.is("kind", "VIRTUAL_COLUMN") || self.text("expression").is_some())
    }

    fn identity(&self) -> CellValue {
        CellValue::Bool(self.text("autoincrement").is_some())
    }
}

fn string(text: impl Into<String>) -> CellValue {
    CellValue::String(text.into())
}

fn number(value: Option<i64>) -> CellValue {
    value.map_or(CellValue::Null, CellValue::I64)
}

async fn show(client: &SnowflakeClient, command: &str) -> StudioResult<Listing> {
    let context = client.context.without_warehouse();
    Ok(collect(client, command, &context).await?.into())
}

/// `SHOW` with `LIMIT … FROM`, page after page. The cursor is an object name,
/// so it is only exact where names are unique: in one schema or account.
async fn show_paged(client: &SnowflakeClient, command: &str) -> StudioResult<Listing> {
    let mut all = Listing::default();
    let mut from: Option<String> = None;
    loop {
        let cursor = match &from {
            Some(name) => format!(" FROM {}", snowflake_string(name)),
            None => String::new(),
        };
        let page = show(client, &format!("{command} LIMIT {SHOW_LIMIT}{cursor}")).await?;
        let full = page.rows.len() >= SHOW_LIMIT;
        let last = page.items().last().and_then(|i| i.text("name"));
        all.extend(page);
        if !full || last.is_none() || last == from {
            return Ok(all);
        }
        from = last;
    }
}

/// `database` is quoted already, by [`database`].
fn in_database(kind: &str, database: &str) -> String {
    format!("SHOW {kind} IN DATABASE {database}")
}

fn database(client: &SnowflakeClient) -> Option<String> {
    client.context.database.as_deref().map(snowflake_ident)
}

/// Kinds whose `SHOW` takes `LIMIT … FROM`.
fn pages(kind: &str) -> bool {
    matches!(kind, "TABLES" | "VIEWS" | "TASKS")
}

/// Every object of `kind` in a schema, or in the whole database. A database
/// listing that reaches the limit is read again schema by schema.
async fn objects(
    client: &SnowflakeClient,
    kind: &str,
    schema: Option<&str>,
) -> StudioResult<Listing> {
    let Some(database) = database(client) else {
        return Ok(Listing::default());
    };
    if let Some(schema) = schema {
        return in_schema(client, kind, &database, schema).await;
    }
    let listing = show(client, &in_database(kind, &database)).await?;
    if listing.rows.len() < SHOW_LIMIT {
        return Ok(listing);
    }
    let mut all = Listing::default();
    for schema in schemas(client).await? {
        let part = in_schema(client, kind, &database, &schema).await?;
        if all.columns.is_empty() {
            all.columns = part.columns;
        }
        all.rows.extend(part.rows);
    }
    Ok(all)
}

/// Like [`objects`], returning an empty listing if the account/role lacks
/// privileges or edition support for that `SHOW` command (e.g. Dynamic Tables,
/// Iceberg Tables, Stages, Streams, Pipes).
async fn objects_optional(
    client: &SnowflakeClient,
    kind: &str,
    schema: Option<&str>,
) -> StudioResult<Listing> {
    match objects(client, kind, schema).await {
        Ok(listing) => Ok(listing),
        Err(
            sqlly_core::StudioError::QueryExecution(_)
            | sqlly_core::StudioError::QueryExecutionMessage(_)
            | sqlly_core::StudioError::PermissionDenied(_),
        ) => {
            tracing::debug!(kind, "optional Snowflake SHOW catalog listing unavailable");
            Ok(Listing::default())
        }
        Err(error) => Err(error),
    }
}

async fn in_schema(
    client: &SnowflakeClient,
    kind: &str,
    database: &str,
    schema: &str,
) -> StudioResult<Listing> {
    let command = format!(
        "SHOW {kind} IN SCHEMA {database}.{}",
        snowflake_ident(schema)
    );
    if pages(kind) {
        return show_paged(client, &command).await;
    }
    let listing = show(client, &command).await?;
    if listing.rows.len() >= SHOW_LIMIT {
        tracing::warn!(
            kind,
            "a Snowflake schema has more entries than SHOW returns"
        );
    }
    Ok(listing)
}

async fn schemas(client: &SnowflakeClient) -> StudioResult<Vec<String>> {
    let Some(database) = database(client) else {
        return Ok(Vec::new());
    };
    let listing = show_paged(client, &in_database("SCHEMAS", &database)).await?;
    Ok(listing.items().filter_map(|i| i.text("name")).collect())
}

/// Objects of one exact name. `LIKE` ignores case and reads `_` and `%` as
/// wildcards, so it only narrows the listing.
async fn named(
    client: &SnowflakeClient,
    kind: &str,
    schema: &str,
    name: &str,
) -> StudioResult<Listing> {
    let Some(database) = database(client) else {
        return Ok(Listing::default());
    };
    let mut listing = show(
        client,
        &format!(
            "SHOW {kind} LIKE {} IN SCHEMA {database}.{}",
            snowflake_string(name),
            snowflake_ident(schema)
        ),
    )
    .await?;
    let keep: Vec<bool> = listing.items().map(|i| i.is("name", name)).collect();
    let mut keep = keep.into_iter();
    listing.rows.retain(|_| keep.next().unwrap_or(false));
    Ok(listing)
}

fn target(client: &SnowflakeClient, schema: &str, name: &str) -> Option<String> {
    Some(format!(
        "{}.{}.{}",
        database(client)?,
        snowflake_ident(schema),
        snowflake_ident(name)
    ))
}

/// The columns of one table or view.
async fn columns_of(client: &SnowflakeClient, schema: &str, object: &str) -> StudioResult<Listing> {
    let Some(target) = target(client, schema, object) else {
        return Ok(Listing::default());
    };
    match show(client, &format!("SHOW COLUMNS IN TABLE {target}")).await {
        Ok(listing) => Ok(listing),
        // The name may be a view; when it is neither, the first error says
        // more about what was asked for.
        Err(error @ sqlly_core::StudioError::QueryExecution(_)) => {
            show(client, &format!("SHOW COLUMNS IN VIEW {target}"))
                .await
                .map_err(|_| error)
        }
        Err(error) => Err(error),
    }
}

/// The argument type list in `NAME(FLOAT, NUMBER) RETURN FLOAT`.
fn argument_types(arguments: &str) -> Option<String> {
    let start = arguments.find('(')?;
    let mut depth = 0usize;
    for (at, c) in arguments[start..].char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    let list = &arguments[start + 1..start + at];
                    // Optional arguments are shown in square brackets.
                    return Some(list.replace(['[', ']'], ""));
                }
            }
            _ => {}
        }
    }
    None
}

/// `(RADIUS FLOAT, "my arg" NUMBER(10,2))` as names and types.
fn signature_parts(signature: &str) -> Vec<(String, String)> {
    let text = signature.trim();
    let text = text
        .strip_prefix('(')
        .and_then(|t| t.strip_suffix(')'))
        .unwrap_or(text);
    let mut parts = Vec::new();
    let (mut depth, mut quoted, mut start) = (0i32, false, 0);
    for (at, c) in text.char_indices() {
        match c {
            '"' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => depth -= 1,
            ',' if !quoted && depth == 0 => {
                parts.push(&text[start..at]);
                start = at + 1;
            }
            _ => {}
        }
    }
    parts.push(&text[start..]);
    parts
        .into_iter()
        .filter_map(|part| {
            let part = part.trim();
            let split = match part.strip_prefix('"') {
                Some(rest) => rest.find('"')? + 2,
                None => part.find(char::is_whitespace)?,
            };
            let (name, kind) = part.split_at(split);
            Some((name.trim_matches('"').to_string(), kind.trim().to_string()))
        })
        .collect()
}

/// Routines a user made: `(listing, type code)`, procedures first. Snowflake
/// lists its built-in ones beside them, and table functions in both lists.
async fn routines(
    client: &SnowflakeClient,
    schema: Option<&str>,
) -> StudioResult<Vec<(Listing, &'static str)>> {
    Ok(vec![
        (objects(client, "PROCEDURES", schema).await?, "P"),
        (objects(client, "USER FUNCTIONS", schema).await?, "FN"),
    ])
}

fn routine_rows(listings: &[(Listing, &'static str)]) -> Vec<Row> {
    let mut seen = HashSet::new();
    let mut rows = Vec::new();
    for (listing, code) in listings {
        for item in listing.items().filter(|i| !i.yes("is_builtin")) {
            let (Some(schema), Some(name)) = (item.text("schema_name"), item.text("name")) else {
                continue;
            };
            let code = if *code == "FN" && item.yes("is_table_function") {
                "TF"
            } else {
                *code
            };
            // Overloads share one entry.
            if !seen.insert((schema.clone(), name.clone(), code)) {
                continue;
            }
            rows.push(vec![
                string(schema),
                string(name),
                string(code),
                item.cell("created_on"),
                CellValue::Null,
            ]);
        }
    }
    rows
}

async fn routine_parameters(
    client: &SnowflakeClient,
    schema: &str,
    object: &str,
) -> StudioResult<Vec<Row>> {
    let Some(target) = target(client, schema, object) else {
        return Ok(Vec::new());
    };
    for (kind, describe) in [("PROCEDURES", "PROCEDURE"), ("USER FUNCTIONS", "FUNCTION")] {
        let listing = named(client, kind, schema, object).await?;
        let Some(types) = listing
            .items()
            .next()
            .and_then(|i| i.text("arguments"))
            .and_then(|a| argument_types(&a))
        else {
            continue;
        };
        let details = show(client, &format!("DESCRIBE {describe} {target}({types})")).await?;
        let signature = details
            .items()
            .find(|i| i.is("property", "signature"))
            .and_then(|i| i.text("value"))
            .unwrap_or_default();
        return Ok(signature_parts(&signature)
            .into_iter()
            .map(|(name, kind)| {
                vec![
                    string(name),
                    string(kind),
                    CellValue::Null,
                    CellValue::Null,
                    CellValue::Null,
                    CellValue::Bool(false),
                    CellValue::Bool(false),
                ]
            })
            .collect());
    }
    Ok(Vec::new())
}

async fn constraints(
    client: &SnowflakeClient,
    schema: &str,
    table: &str,
) -> StudioResult<Vec<Row>> {
    let Some(target) = target(client, schema, table) else {
        return Ok(Vec::new());
    };
    let mut seen = HashSet::new();
    let mut rows = Vec::new();
    for (kind, column, label) in [
        ("PRIMARY KEYS", "constraint_name", "PRIMARY KEY"),
        ("UNIQUE KEYS", "constraint_name", "UNIQUE"),
        ("IMPORTED KEYS", "fk_name", "FOREIGN KEY"),
    ] {
        let listing = show(client, &format!("SHOW {kind} IN TABLE {target}")).await?;
        for name in listing.items().filter_map(|i| i.text(column)) {
            if seen.insert(name.clone()) {
                rows.push(vec![string(name), string(label)]);
            }
        }
    }
    Ok(rows)
}

fn matches_name(value: Option<&str>, wanted: Option<&str>) -> bool {
    wanted.is_none_or(|w| value.is_some_and(|v| v.eq_ignore_ascii_case(w)))
}

async fn comments(
    client: &SnowflakeClient,
    schema: Option<&str>,
    table: Option<&str>,
    search: Option<&str>,
) -> StudioResult<Vec<Row>> {
    let search = search.map(str::to_lowercase);
    let mut rows = Vec::new();
    for (kind, owner, column) in [
        ("TABLES", "name", None),
        ("VIEWS", "name", None),
        ("COLUMNS", "table_name", Some("column_name")),
    ] {
        let listing = objects(client, kind, schema).await?;
        for item in listing.items() {
            let (Some(owner), Some(comment)) = (item.text(owner), item.text("comment")) else {
                continue;
            };
            let column = column.and_then(|c| item.text(c));
            let found = search.as_deref().is_none_or(|s| {
                [Some(&owner), column.as_ref(), Some(&comment)]
                    .into_iter()
                    .flatten()
                    .any(|text| text.to_lowercase().contains(s))
            });
            if found && matches_name(Some(&owner), table) {
                rows.push(vec![
                    item.cell("schema_name"),
                    string(owner),
                    column.map_or(CellValue::Null, CellValue::String),
                    string(comment),
                ]);
            }
        }
    }
    Ok(rows)
}

/// `[schema, name, created]` of every object the filter keeps.
fn object_rows(listing: &Listing, keep: impl Fn(&Item<'_>) -> bool) -> Vec<Row> {
    listing
        .items()
        .filter(keep)
        .map(|i| {
            vec![
                i.cell("schema_name"),
                i.cell("name"),
                i.cell("created_on"),
                CellValue::Null,
            ]
        })
        .collect()
}

fn inventory_rows(listing: &Listing, kind: &str) -> Vec<Row> {
    listing
        .items()
        .map(|i| {
            let bytes = i.text("bytes").and_then(|b| b.parse::<i64>().ok());
            vec![
                string(kind),
                i.cell("schema_name"),
                i.cell("name"),
                i.number("rows"),
                number(bytes.map(|b| b / 1024)),
                i.cell("created_on"),
                CellValue::Null,
                i.cell("comment"),
            ]
        })
        .collect()
}

/// Rows of a key listing, in key order.
fn key_rows(listing: &Listing, name: &str, columns: &[&str]) -> Vec<Row> {
    let mut items: Vec<Item<'_>> = listing.items().collect();
    items.sort_by_key(|i| {
        (
            i.text(columns[1]),
            i.text(columns[2]),
            i.text(name),
            i.text("key_sequence").and_then(|s| s.parse::<i64>().ok()),
        )
    });
    items
        .iter()
        .map(|i| columns.iter().map(|c| i.cell(c)).collect())
        .collect()
}

async fn object_general(
    client: &SnowflakeClient,
    schema: &str,
    object: &str,
) -> StudioResult<Vec<Row>> {
    for (kind, label) in [
        ("TABLES", "TABLE"),
        ("VIEWS", "VIEW"),
        ("PROCEDURES", "PROCEDURE"),
        ("USER FUNCTIONS", "FUNCTION"),
    ] {
        let listing = named(client, kind, schema, object).await?;
        if let Some(i) = listing.items().next() {
            return Ok(vec![vec![
                i.cell("schema_name"),
                i.cell("name"),
                string(label),
                i.cell("created_on"),
                CellValue::Null,
            ]]);
        }
    }
    Ok(Vec::new())
}

async fn all_columns(client: &SnowflakeClient) -> StudioResult<Listing> {
    let Some(database) = database(client) else {
        return Ok(Listing::default());
    };
    if let Some(active_schema) = client.context.schema.as_deref() {
        return in_schema(client, "COLUMNS", &database, active_schema).await;
    }
    let listing = show(client, &in_database("COLUMNS", &database)).await?;
    if listing.rows.len() < SHOW_LIMIT {
        return Ok(listing);
    }
    let mut all_schemas: Vec<String> = schemas(client)
        .await?
        .into_iter()
        .filter(|s| !s.eq_ignore_ascii_case("INFORMATION_SCHEMA"))
        .collect();
    if all_schemas.len() > MAX_ALL_COLUMNS_SCHEMAS {
        tracing::warn!(
            total = all_schemas.len(),
            cap = MAX_ALL_COLUMNS_SCHEMAS,
            "capping Snowflake AllColumns schema scan to avoid stalling on a large database"
        );
        all_schemas.truncate(MAX_ALL_COLUMNS_SCHEMAS);
    }
    let mut stream = futures::stream::iter(all_schemas)
        .map(|schema| {
            let database = database.clone();
            async move { in_schema(client, "COLUMNS", &database, &schema).await }
        })
        .buffer_unordered(SCHEMA_SCAN_CONCURRENCY);
    let mut all = Listing::default();
    while let Some(part) = stream.next().await {
        let part = part?;
        if all.columns.is_empty() {
            all.columns = part.columns;
        }
        all.rows.extend(part.rows);
    }
    Ok(all)
}

async fn object_definition(
    client: &SnowflakeClient,
    schema: &str,
    object: &str,
) -> StudioResult<Vec<Row>> {
    let Some(db) = client.context.database.as_deref() else {
        return Ok(Vec::new());
    };
    let mut resolved: Option<(&'static str, Option<String>, Option<String>)> = None;
    for (show_kind, ddl_kind) in [
        ("TABLES", "TABLE"),
        ("VIEWS", "VIEW"),
        ("DYNAMIC TABLES", "DYNAMIC_TABLE"),
        ("PROCEDURES", "PROCEDURE"),
        ("USER FUNCTIONS", "FUNCTION"),
        ("TASKS", "TASK"),
        ("STREAMS", "STREAM"),
        ("STAGES", "STAGE"),
        ("PIPES", "PIPE"),
    ] {
        let listing = match named(client, show_kind, schema, object).await {
            Ok(listing) => listing,
            Err(
                sqlly_core::StudioError::QueryExecution(_)
                | sqlly_core::StudioError::QueryExecutionMessage(_),
            ) => continue,
            Err(error) => return Err(error),
        };
        let Some(item) = listing.items().next() else {
            continue;
        };
        let kind = if show_kind == "TABLES" && item.yes("is_dynamic") {
            "DYNAMIC_TABLE"
        } else {
            ddl_kind
        };
        let signature = matches!(kind, "PROCEDURE" | "FUNCTION")
            .then(|| item.text("arguments").and_then(|a| argument_types(&a)))
            .flatten();
        let view_fallback = (show_kind == "VIEWS").then(|| item.text("text")).flatten();
        resolved = Some((kind, signature, view_fallback));
        break;
    }

    let Some((ddl_kind, signature, view_fallback)) = resolved else {
        return Ok(Vec::new());
    };

    let sql = get_ddl_sql(ddl_kind, db, schema, object, signature.as_deref());
    match collect(client, &sql, &client.context).await {
        Ok(set) => {
            let ddl = set
                .columns
                .first()
                .zip(set.rows.first().and_then(|row| row.first()))
                .and_then(|(col, val)| match col.decode(val) {
                    CellValue::String(text) if !text.is_empty() => Some(text),
                    _ => None,
                });
            if let Some(ddl) = ddl {
                return Ok(vec![vec![string(ddl)]]);
            }
        }
        Err(
            sqlly_core::StudioError::QueryExecution(_)
            | sqlly_core::StudioError::QueryExecutionMessage(_),
        ) => {}
        Err(error) => return Err(error),
    }

    Ok(view_fallback
        .map(|text| vec![vec![string(text)]])
        .unwrap_or_default())
}

pub(super) async fn warehouse_is_visible(
    client: &SnowflakeClient,
    warehouse: &str,
) -> StudioResult<bool> {
    let listing = show(client, "SHOW WAREHOUSES").await?;
    // Beyond the limit an absent name proves nothing.
    Ok(listing.rows.len() >= SHOW_LIMIT || listing.items().any(|i| i.is("name", warehouse)))
}

/// Answer one catalog request, in the column order its reader expects.
pub(super) async fn run(
    client: &SnowflakeClient,
    request: &CatalogRequest,
) -> StudioResult<MaterializedResultSet> {
    use CatalogRequest as R;
    let null = || CellValue::Null;
    let rows: Vec<Row> = match request {
        R::Nothing { .. } => Vec::new(),
        R::Capability => vec![vec![
            string("Snowflake"),
            string("Snowflake"),
            string("Snowflake"),
            null(),
            null(),
            string(&client.wire.profile.server),
            CellValue::Bool(false),
        ]],
        R::Configuration => show(client, "SHOW PARAMETERS")
            .await?
            .items()
            .map(|i| vec![i.cell("key"), i.cell("value"), i.cell("level"), null()])
            .collect(),
        R::Databases => show_paged(client, "SHOW DATABASES")
            .await?
            .items()
            .map(|i| vec![i.cell("name"), string("ONLINE"), null()])
            .collect(),
        R::DatabaseGeneral { database } => show_paged(client, "SHOW DATABASES")
            .await?
            .items()
            .filter(|i| i.is("name", database))
            .map(|i| {
                vec![
                    i.cell("name"),
                    string("ONLINE"),
                    null(),
                    null(),
                    null(),
                    i.cell("created_on"),
                    null(),
                    i.cell("owner"),
                ]
            })
            .collect(),
        R::Schemas => schemas(client)
            .await?
            .into_iter()
            .map(|name| vec![string(name)])
            .collect(),
        // Counting would mean listing every object of the database.
        R::SchemaObjectCounts => schemas(client)
            .await?
            .into_iter()
            .map(|name| vec![string(name), null()])
            .collect(),
        R::Tables { schema } => {
            let listing = objects(client, "TABLES", schema.as_deref()).await?;
            object_rows(&listing, |i| !i.yes("is_external"))
        }
        R::Views { schema } => {
            let listing = objects(client, "VIEWS", schema.as_deref()).await?;
            object_rows(&listing, |i| !i.yes("is_materialized"))
        }
        R::ExternalTables { schema } => {
            let listing = objects(client, "EXTERNAL TABLES", schema.as_deref()).await?;
            object_rows(&listing, |_| true)
        }
        R::DynamicTables { schema } => {
            objects_optional(client, "DYNAMIC TABLES", schema.as_deref())
                .await?
                .items()
                .map(|i| {
                    vec![
                        i.cell("schema_name"),
                        i.cell("name"),
                        i.cell("created_on"),
                        i.cell("target_lag"),
                        i.cell("warehouse"),
                        i.cell("scheduling_state"),
                        i.cell("comment"),
                    ]
                })
                .collect()
        }
        R::IcebergTables { schema } => {
            objects_optional(client, "ICEBERG TABLES", schema.as_deref())
                .await?
                .items()
                .map(|i| {
                    vec![
                        i.cell("schema_name"),
                        i.cell("name"),
                        i.cell("created_on"),
                        i.cell("catalog_name"),
                        i.cell("external_volume_name"),
                        i.cell("comment"),
                    ]
                })
                .collect()
        }
        R::Stages { schema } => objects_optional(client, "STAGES", schema.as_deref())
            .await?
            .items()
            .map(|i| {
                vec![
                    i.cell("schema_name"),
                    i.cell("name"),
                    i.cell("created_on"),
                    i.cell("type"),
                    i.cell("url"),
                    i.cell("comment"),
                ]
            })
            .collect(),
        R::Streams { schema } => objects_optional(client, "STREAMS", schema.as_deref())
            .await?
            .items()
            .map(|i| {
                vec![
                    i.cell("schema_name"),
                    i.cell("name"),
                    i.cell("created_on"),
                    i.cell("table_name"),
                    i.cell("source_type"),
                    i.cell("mode"),
                    i.cell("stale"),
                    i.cell("comment"),
                ]
            })
            .collect(),
        R::Pipes { schema } => objects_optional(client, "PIPES", schema.as_deref())
            .await?
            .items()
            .map(|i| {
                vec![
                    i.cell("schema_name"),
                    i.cell("name"),
                    i.cell("created_on"),
                    i.cell("definition"),
                    i.cell("notification_channel"),
                    i.cell("comment"),
                ]
            })
            .collect(),
        R::MaterializedViews { schema } => objects(client, "VIEWS", schema.as_deref())
            .await?
            .items()
            .filter(|i| i.yes("is_materialized"))
            .map(|i| vec![i.cell("schema_name"), i.cell("name"), CellValue::Bool(true)])
            .collect(),
        R::Routines { schema } => routine_rows(&routines(client, schema.as_deref()).await?),
        R::Inventory { schema } => {
            let tables = objects(client, "TABLES", schema.as_deref()).await?;
            let views = objects(client, "VIEWS", schema.as_deref()).await?;
            let mut rows = inventory_rows(&tables, "TABLE");
            rows.extend(inventory_rows(&views, "VIEW"));
            rows
        }
        R::Comments {
            schema,
            table,
            search,
        } => {
            comments(
                client,
                schema.as_deref(),
                table.as_deref(),
                search.as_deref(),
            )
            .await?
        }
        R::Columns { schema, object } => columns_of(client, schema, object)
            .await?
            .items()
            .map(|i| {
                let kind = i.column_type();
                // The type name already carries its length and precision.
                vec![
                    i.cell("column_name"),
                    string(kind.label()),
                    null(),
                    null(),
                    null(),
                    i.nullable(&kind),
                    i.identity(),
                    i.computed(),
                ]
            })
            .collect(),
        R::AllColumns => all_columns(client)
            .await?
            .items()
            .map(|i| {
                let kind = i.column_type();
                vec![
                    i.cell("schema_name"),
                    i.cell("table_name"),
                    i.cell("column_name"),
                    string(kind.label()),
                    i.nullable(&kind),
                    i.identity(),
                ]
            })
            .collect(),
        R::ColumnGeneral {
            schema,
            table,
            column,
        } => columns_of(client, schema, table)
            .await?
            .items()
            .enumerate()
            .filter(|(_, i)| i.is("column_name", column))
            .map(|(at, i)| {
                let kind = i.column_type();
                vec![
                    i.cell("schema_name"),
                    i.cell("table_name"),
                    i.cell("column_name"),
                    number(i64::try_from(at + 1).ok()),
                    string(kind.label()),
                    number(kind.length),
                    number(kind.precision),
                    number(kind.scale),
                    i.nullable(&kind),
                    i.cell("default"),
                    i.identity(),
                    i.computed(),
                    null(),
                ]
            })
            .collect(),
        R::ColumnDefaults { schema, table } => columns_of(client, schema, table)
            .await?
            .items()
            .filter(|i| i.text("default").is_some())
            .map(|i| vec![i.cell("column_name"), i.cell("default"), null()])
            .collect(),
        R::ForeignKeys => {
            let listing = objects(client, "IMPORTED KEYS", None).await?;
            key_rows(
                &listing,
                "fk_name",
                &[
                    "fk_name",
                    "fk_schema_name",
                    "fk_table_name",
                    "fk_column_name",
                    "pk_schema_name",
                    "pk_table_name",
                    "pk_column_name",
                ],
            )
        }
        R::PrimaryKeys => {
            let listing = objects(client, "PRIMARY KEYS", None).await?;
            listing
                .items()
                .map(|i| {
                    vec![
                        i.cell("schema_name"),
                        i.cell("table_name"),
                        i.cell("column_name"),
                        i.number("key_sequence"),
                    ]
                })
                .collect()
        }
        R::RoutineParameters { schema, object } => {
            routine_parameters(client, schema, object).await?
        }
        R::Constraints { schema, table } => constraints(client, schema, table).await?,
        R::Sequences { schema } => objects(client, "SEQUENCES", schema.as_deref())
            .await?
            .items()
            .map(|i| {
                vec![
                    i.cell("schema_name"),
                    i.cell("name"),
                    string("NUMBER"),
                    null(),
                    i.cell("interval"),
                    i.cell("next_value"),
                ]
            })
            .collect(),
        R::Tasks { schema } => objects(client, "TASKS", schema.as_deref())
            .await?
            .items()
            .map(|i| {
                vec![
                    i.cell("schema_name"),
                    i.cell("name"),
                    i.cell("state"),
                    string("TASK"),
                    i.cell("schedule"),
                    i.cell("definition"),
                ]
            })
            .collect(),
        R::TableGeneral { schema, table } => named(client, "TABLES", schema, table)
            .await?
            .items()
            .map(|i| {
                vec![
                    i.cell("schema_name"),
                    i.cell("name"),
                    i.cell("created_on"),
                    null(),
                    i.number("rows"),
                ]
            })
            .collect(),
        R::ObjectGeneral { schema, object } => object_general(client, schema, object).await?,
        R::ObjectDefinition { schema, object } => object_definition(client, schema, object).await?,
    };
    Ok(MaterializedResultSet {
        columns: request.columns().into_iter().map(result_column).collect(),
        rows,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn listing(columns: &[&str], rows: Value) -> Listing {
        Listing {
            columns: columns
                .iter()
                .map(|name| ColumnType {
                    name: Some(name.to_string()),
                    kind: Some("text".into()),
                    ..ColumnType::default()
                })
                .collect(),
            rows: serde_json::from_value(rows).unwrap(),
        }
    }

    #[test]
    fn a_page_that_repeats_its_cursor_adds_no_duplicate() {
        let columns = ["name", "schema_name"];
        let mut all = listing(&columns, json!([["A", "S"], ["B", "S"]]));
        all.extend(listing(
            &columns,
            json!([["B", "S"], ["B", "T"], ["C", "S"]]),
        ));
        let names: Vec<_> = all.items().filter_map(|i| i.text("name")).collect();
        assert_eq!(names, ["A", "B", "B", "C"]);
    }

    #[test]
    fn column_types_are_read_from_their_json() {
        let l = listing(
            &["column_name", "data_type", "null?", "kind"],
            json!([
                [
                    "A",
                    "{\"type\":\"FIXED\",\"precision\":10,\"scale\":2,\"nullable\":false}",
                    "NOT_NULL",
                    "COLUMN"
                ],
                ["B", "garbage", "true", "VIRTUAL_COLUMN"]
            ]),
        );
        let items: Vec<_> = l.items().collect();
        let first = items[0].column_type();
        assert_eq!(first.label(), "NUMBER(10,2)");
        assert_eq!(items[0].nullable(&first), CellValue::Bool(false));
        assert_eq!(items[0].computed(), CellValue::Bool(false));
        assert_eq!(items[1].column_type().label(), "unknown");
        assert_eq!(items[1].computed(), CellValue::Bool(true));
    }

    #[test]
    fn signatures_are_split_into_arguments() {
        assert_eq!(
            argument_types("AREA(FLOAT, NUMBER(10,2) [, VARCHAR]) RETURN TABLE (A NUMBER)")
                .as_deref(),
            Some("FLOAT, NUMBER(10,2) , VARCHAR")
        );
        assert_eq!(argument_types("broken"), None);
        assert_eq!(argument_types("broken(FLOAT"), None);
        let parts = signature_parts("(RADIUS FLOAT, \"my arg\" NUMBER(10,2))");
        assert_eq!(
            parts,
            [
                ("RADIUS".to_string(), "FLOAT".to_string()),
                ("my arg".to_string(), "NUMBER(10,2)".to_string())
            ]
        );
        assert!(signature_parts("()").is_empty());
    }

    #[test]
    fn built_in_routines_and_overloads_are_left_out() {
        let columns = ["name", "schema_name", "is_builtin", "is_table_function"];
        let rows = routine_rows(&[
            (
                listing(
                    &columns,
                    json!([
                        ["ABS", "", "Y", "N"],
                        ["P", "S", "N", "N"],
                        ["P", "S", "N", "N"]
                    ]),
                ),
                "P",
            ),
            (listing(&columns, json!([["F", "S", "N", "Y"]])), "FN"),
        ]);
        let codes: Vec<_> = rows.iter().map(|r| (r[1].clone(), r[2].clone())).collect();
        assert_eq!(
            codes,
            [(string("P"), string("P")), (string("F"), string("TF"))]
        );
    }
}
