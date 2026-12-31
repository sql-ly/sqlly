//! Catalog answers from the Unity Catalog REST API, which needs no running
//! warehouse.
//!
//! [`answer`] turns a [`CatalogRequest`] into rows of exactly the shape
//! [`CatalogRequest::columns`] names. What REST does not report (row counts,
//! sizes) is NULL, never zero.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use chrono::DateTime;
use futures::StreamExt;
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlly_core::{CellValue, DisplayMessage, StudioError, StudioResult};
use sqlly_intel::metadata::databricks_dialect::CatalogRequest;

use super::api::{self, UNITY_CATALOG, Warehouse, full_name_segment, parse_json, text, uint};
use super::http::{Api, CallError};

/// Requests running side by side. Low, because the workspace limits calls per
/// second across every tool its users have.
const PARALLEL_CALLS: usize = 4;

/// Tables read for a whole-catalog question. Each page holds only 50, so a
/// huge catalog would otherwise cost thousands of calls for one completion
/// list.
const MAX_BULK_TABLES: usize = 2_000;

/// Tables asked one by one for their keys, which no list call reports.
const MAX_KEY_LOOKUPS: usize = 200;

/// Pages followed before a list is taken to be endless.
const MAX_PAGES: usize = 1_000;

/// Building one completion catalog asks the whole-catalog question several
/// times in a row; they share one read.
const BULK_LIFETIME: Duration = Duration::from_secs(20);

const MAX_CACHED_CATALOGS: usize = 8;

/// Present in every catalog and made of views over the catalog itself.
const INFORMATION_SCHEMA: &str = "information_schema";

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Answer {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<CellValue>>,
    /// Why the answer is not complete, when it is not.
    pub notice: Option<DisplayMessage>,
}

/// Where the questions are asked.
pub(super) struct Scope<'a> {
    pub api: &'a Api,
    pub catalog: Option<&'a str>,
    pub schema: Option<&'a str>,
    pub warehouse_id: &'a str,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ColumnInfo {
    name: String,
    type_text: String,
    nullable: bool,
    comment: Option<String>,
    default: Option<String>,
    identity: bool,
    /// The identity column rejects explicit values (`GENERATED ALWAYS`).
    identity_always: bool,
    generated: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct TableInfo {
    schema: String,
    name: String,
    kind: String,
    format: Option<String>,
    location: Option<String>,
    comment: Option<String>,
    created: Option<String>,
    updated: Option<String>,
    view_definition: Option<String>,
    columns: Vec<ColumnInfo>,
    constraints: Vec<Constraint>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Rule {
    PrimaryKey(Vec<String>),
    ForeignKey {
        columns: Vec<String>,
        parent: String,
        parent_columns: Vec<String>,
    },
    Check(String),
    /// Known by name only.
    Named,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Constraint {
    name: String,
    rule: Rule,
}

fn cell(value: &str) -> CellValue {
    CellValue::String(value.to_string())
}

fn optional(value: Option<&str>) -> CellValue {
    value.map_or(CellValue::Null, cell)
}

fn flag(value: bool) -> CellValue {
    CellValue::I64(value.into())
}

fn owned(value: &Value, field: &str) -> Option<String> {
    text(value, field).map(str::to_string)
}

fn strings(value: &Value, field: &str) -> Vec<String> {
    value
        .get(field)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect()
}

/// A millisecond timestamp field as `YYYY-MM-DD HH:MM:SS` in UTC.
fn moment(value: &Value, field: &str) -> Option<String> {
    let millis = i64::try_from(value.get(field).and_then(uint)?).ok()?;
    Some(
        DateTime::from_timestamp_millis(millis)?
            .format("%Y-%m-%d %H:%M:%S")
            .to_string(),
    )
}

fn parse_column(value: &Value) -> ColumnInfo {
    // `type_json` is the Spark field as JSON text. The keys of its metadata
    // are Delta's own and not part of the REST reference, so their absence
    // means "not known", and the column simply shows no default.
    let field: Value = text(value, "type_json")
        .and_then(|json| serde_json::from_str(json).ok())
        .unwrap_or_default();
    let metadata = field.get("metadata").cloned().unwrap_or_default();
    ColumnInfo {
        name: owned(value, "name").unwrap_or_default(),
        type_text: text(value, "type_text")
            .or_else(|| text(value, "type_name"))
            .unwrap_or_default()
            .to_string(),
        nullable: value.get("nullable").and_then(Value::as_bool) != Some(false),
        comment: owned(value, "comment"),
        default: owned(&metadata, "CURRENT_DEFAULT"),
        identity: metadata.get("delta.identity.start").is_some(),
        identity_always: metadata.get("delta.identity.start").is_some()
            && metadata
                .get("delta.identity.allowExplicitInsert")
                .and_then(Value::as_bool)
                != Some(true),
        generated: metadata.get("delta.generationExpression").is_some(),
    }
}

fn parse_table(value: &Value) -> Option<TableInfo> {
    let items = |field: &str| value.get(field).and_then(Value::as_array);
    let mut columns: Vec<&Value> = items("columns").into_iter().flatten().collect();
    columns.sort_by_key(|c| c.get("position").and_then(uint));
    let mut constraints: Vec<Constraint> = items("table_constraints")
        .into_iter()
        .flatten()
        .filter_map(parse_constraint)
        .collect();
    let properties = value.get("properties").and_then(Value::as_object);
    for (key, expression) in properties.into_iter().flatten() {
        if let (Some(name), Some(expression)) =
            (key.strip_prefix("delta.constraints."), expression.as_str())
        {
            constraints.push(Constraint {
                name: name.to_string(),
                rule: Rule::Check(expression.to_string()),
            });
        }
    }
    Some(TableInfo {
        schema: owned(value, "schema_name")?,
        name: owned(value, "name")?,
        kind: owned(value, "table_type").unwrap_or_default(),
        format: owned(value, "data_source_format"),
        location: owned(value, "storage_location"),
        comment: owned(value, "comment"),
        created: moment(value, "created_at"),
        updated: moment(value, "updated_at"),
        view_definition: owned(value, "view_definition"),
        columns: columns.into_iter().map(parse_column).collect(),
        constraints,
    })
}

fn parse_constraint(value: &Value) -> Option<Constraint> {
    let (body, rule) = if let Some(key) = value.get("primary_key_constraint") {
        (key, Rule::PrimaryKey(strings(key, "child_columns")))
    } else if let Some(key) = value.get("foreign_key_constraint") {
        let rule = Rule::ForeignKey {
            columns: strings(key, "child_columns"),
            parent: owned(key, "parent_table")?,
            parent_columns: strings(key, "parent_columns"),
        };
        (key, rule)
    } else {
        (value.get("named_table_constraint")?, Rule::Named)
    };
    Some(Constraint {
        name: owned(body, "name").unwrap_or_default(),
        rule,
    })
}

fn is_view(kind: &str) -> bool {
    matches!(kind, "VIEW" | "MATERIALIZED_VIEW" | "METRIC_VIEW")
}

fn inventory_kind(kind: &str) -> &'static str {
    match kind {
        "MATERIALIZED_VIEW" => "MATERIALIZED VIEW",
        "STREAMING_TABLE" => "STREAMING TABLE",
        "VIEW" | "METRIC_VIEW" => "VIEW",
        _ => "TABLE",
    }
}

/// `catalog.schema.name` as its last two parts. Unity Catalog names hold no
/// dots.
fn split_full_name(full: &str) -> Option<(&str, &str, &str)> {
    let mut parts = full.splitn(3, '.');
    Some((parts.next()?, parts.next()?, parts.next()?))
}

/// A name in backticks.
fn quoted(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

fn sql_string(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

async fn list(api: &Api, kind: &str, query: &[(&str, String)]) -> Result<Vec<Value>, CallError> {
    let path = format!("{UNITY_CATALOG}/{kind}");
    // `table-summaries` answers under `tables`; `models` answers under `registered_models`.
    let key = match kind {
        "table-summaries" => "tables",
        "models" => "registered_models",
        other => other,
    };
    let mut out = Vec::new();
    let mut page: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let mut query = query.to_vec();
        // Zero asks for the server's own page size; leaving it out asks for
        // everything in one reply, which the API is retiring.
        query.push(("max_results", "0".to_string()));
        if let Some(token) = &page {
            query.push(("page_token", token.clone()));
        }
        let reply = api.get(&path, &query).await?;
        let mut reply = parse_json(&reply).map_err(|e| CallError::Unusable(e.0))?;
        if let Some(Value::Array(items)) = reply.get_mut(key).map(Value::take) {
            out.extend(items);
        }
        // An empty page may still name a next one.
        let next = owned(&reply, "next_page_token");
        if next.is_none() {
            return Ok(out);
        }
        if next == page {
            break;
        }
        page = next;
    }
    Err(CallError::Unusable(format!(
        "the list of {kind} did not end, so SQLLY stopped reading it"
    )))
}

async fn get_item(api: &Api, kind: &str, name: &[&str]) -> Result<Value, CallError> {
    let path = format!("{UNITY_CATALOG}/{kind}/{}", full_name_segment(name));
    let reply = api.get(&path, &[]).await?;
    parse_json(&reply).map_err(|e| CallError::Unusable(e.0))
}

/// Whether the catalog, or the schema in it, exists. `None` when the server
/// would not say.
pub(super) async fn exists(api: &Api, name: &[&str]) -> Option<bool> {
    let kind = if name.len() == 1 {
        "catalogs"
    } else {
        "schemas"
    };
    match get_item(api, kind, name).await {
        Ok(_) => Some(true),
        Err(error) if error.is_not_found() => Some(false),
        Err(_) => None,
    }
}

pub(super) async fn catalog_names(api: &Api) -> Result<Vec<String>, CallError> {
    let items = list(api, "catalogs", &[("include_browse", "true".to_string())]).await?;
    let mut names: Vec<String> = items.iter().filter_map(|c| owned(c, "name")).collect();
    names.sort();
    Ok(names)
}

/// Every table of a catalog, as far as [`MAX_BULK_TABLES`] allows.
#[derive(Default)]
struct Bulk {
    tables: Vec<TableInfo>,
    cut_off: bool,
}

type BulkKey = [u8; 32];
type BulkCache = parking_lot::Mutex<HashMap<BulkKey, (Instant, Arc<Bulk>)>>;

fn bulk_cache() -> &'static BulkCache {
    static CACHE: OnceLock<BulkCache> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

impl Scope<'_> {
    fn catalog(&self) -> StudioResult<&str> {
        self.catalog.ok_or_else(|| {
            StudioError::InvalidProfileMessage(DisplayMessage::new(
                "services.databricks.errors.no_catalog",
                "Choose a catalog first: this connection names none, so SQLLY does not know whose schemas to list.",
            ))
        })
    }

    /// Two users can see different tables, so the token takes part in the key.
    fn bulk_key(&self, catalog: &str) -> BulkKey {
        let mut hash = Sha256::new();
        for part in [self.api.base_url(), catalog, &self.api.token()] {
            hash.update(part.as_bytes());
            hash.update([0]);
        }
        hash.finalize().into()
    }

    async fn schema_names(&self) -> StudioResult<Vec<String>> {
        let query = [("catalog_name", self.catalog()?.to_string())];
        let items = list(self.api, "schemas", &query)
            .await
            .map_err(CallError::into_studio)?;
        let mut names: Vec<String> = items.iter().filter_map(|s| owned(s, "name")).collect();
        names.sort();
        Ok(names)
    }

    /// `(schema, name, table type)` of every table, or of one schema's.
    async fn summaries(&self, schema: Option<&str>) -> StudioResult<Vec<(String, String, String)>> {
        let mut query = vec![("catalog_name", self.catalog()?.to_string())];
        if let Some(schema) = schema {
            // A LIKE pattern: `_` in the name may match more schemas, which
            // the filter below drops.
            query.push(("schema_name_pattern", schema.to_string()));
        }
        let items = list(self.api, "table-summaries", &query)
            .await
            .map_err(CallError::into_studio)?;
        let mut out: Vec<_> = items
            .iter()
            .filter_map(|item| {
                let (_, in_schema, name) = split_full_name(text(item, "full_name")?)?;
                schema
                    .is_none_or(|s| s.eq_ignore_ascii_case(in_schema))
                    .then(|| {
                        (
                            in_schema.to_string(),
                            name.to_string(),
                            owned(item, "table_type").unwrap_or_default(),
                        )
                    })
            })
            .collect();
        out.sort();
        Ok(out)
    }

    async fn tables_in(&self, schema: &str) -> StudioResult<Vec<TableInfo>> {
        let query = [
            ("catalog_name", self.catalog()?.to_string()),
            ("schema_name", schema.to_string()),
            ("omit_properties", "true".to_string()),
        ];
        let items = list(self.api, "tables", &query)
            .await
            .map_err(CallError::into_studio)?;
        let mut tables: Vec<TableInfo> = items.iter().filter_map(parse_table).collect();
        tables.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(tables)
    }

    async fn bulk(&self) -> StudioResult<Arc<Bulk>> {
        let key = self.bulk_key(self.catalog()?);
        if let Some((read_at, bulk)) = bulk_cache().lock().get(&key)
            && read_at.elapsed() < BULK_LIFETIME
        {
            return Ok(Arc::clone(bulk));
        }
        let mut schemas = self.schema_names().await?;
        schemas.retain(|s| !s.eq_ignore_ascii_case(INFORMATION_SCHEMA));
        // The default schema first, so a cut-off list still holds it.
        schemas.sort_by_key(|s| !self.schema.is_some_and(|d| d.eq_ignore_ascii_case(s)));
        let mut bulk = Bulk::default();
        {
            let mut lists = futures::stream::iter(schemas)
                .map(|schema| async move { self.tables_in(&schema).await })
                .buffered(PARALLEL_CALLS);
            while let Some(tables) = lists.next().await {
                // One unreadable schema must not empty the whole catalog.
                match tables {
                    Ok(tables) => bulk.tables.extend(tables),
                    Err(StudioError::PermissionDenied(_)) => bulk.cut_off = true,
                    Err(error) => return Err(error),
                }
                if bulk.tables.len() >= MAX_BULK_TABLES {
                    bulk.cut_off = true;
                    break;
                }
            }
        }
        let bulk = Arc::new(bulk);
        let mut cache = bulk_cache().lock();
        cache.retain(|_, (read_at, _)| read_at.elapsed() < BULK_LIFETIME);
        if cache.len() < MAX_CACHED_CATALOGS {
            cache.insert(key, (Instant::now(), Arc::clone(&bulk)));
        }
        Ok(bulk)
    }

    async fn table(&self, schema: &str, table: &str) -> StudioResult<Option<TableInfo>> {
        match get_item(self.api, "tables", &[self.catalog()?, schema, table]).await {
            Ok(value) => Ok(parse_table(&value)),
            Err(error) if error.is_not_found() => Ok(None),
            Err(error) => Err(error.into_studio()),
        }
    }

    async fn function(&self, schema: &str, name: &str) -> StudioResult<Option<Value>> {
        match get_item(self.api, "functions", &[self.catalog()?, schema, name]).await {
            Ok(value) => Ok(Some(value)),
            Err(error) if error.is_not_found() => Ok(None),
            Err(error) => Err(error.into_studio()),
        }
    }

    async fn functions(&self, schema: Option<&str>) -> StudioResult<Vec<Value>> {
        self.schema_items("functions", schema, false).await
    }

    async fn volumes(
        &self,
        schema: Option<&str>,
        optional_endpoint: bool,
    ) -> StudioResult<Vec<Value>> {
        self.schema_items("volumes", schema, optional_endpoint)
            .await
    }

    async fn volume(&self, schema: &str, name: &str) -> StudioResult<Option<Value>> {
        match get_item(self.api, "volumes", &[self.catalog()?, schema, name]).await {
            Ok(value) => Ok(Some(value)),
            Err(error) if error.is_not_found() => Ok(None),
            Err(CallError::Refused(error)) if error.status == 403 => Ok(None),
            Err(error) => Err(error.into_studio()),
        }
    }

    async fn models(
        &self,
        schema: Option<&str>,
        optional_endpoint: bool,
    ) -> StudioResult<Vec<Value>> {
        self.schema_items("models", schema, optional_endpoint).await
    }

    async fn model(&self, schema: &str, name: &str) -> StudioResult<Option<Value>> {
        match get_item(self.api, "models", &[self.catalog()?, schema, name]).await {
            Ok(value) => Ok(Some(value)),
            Err(error) if error.is_not_found() => Ok(None),
            Err(CallError::Refused(error)) if error.status == 403 => Ok(None),
            Err(error) => Err(error.into_studio()),
        }
    }

    async fn schema_items(
        &self,
        kind: &str,
        schema: Option<&str>,
        optional_endpoint: bool,
    ) -> StudioResult<Vec<Value>> {
        let catalog = self.catalog()?;
        // The API lists one schema at a time.
        let schemas = match schema {
            Some(schema) => vec![schema.to_string()],
            None => {
                let mut schemas = self.schema_names().await?;
                schemas.retain(|s| !s.eq_ignore_ascii_case(INFORMATION_SCHEMA));
                schemas
            }
        };
        let mut lists = futures::stream::iter(schemas)
            .map(|schema| async move {
                let query = [
                    ("catalog_name", catalog.to_string()),
                    ("schema_name", schema),
                ];
                list(self.api, kind, &query).await
            })
            .buffered(PARALLEL_CALLS);
        let mut out = Vec::new();
        while let Some(items) = lists.next().await {
            match items {
                Ok(items) => out.extend(items),
                Err(CallError::Refused(error))
                    if (schema.is_none() && error.status == 403)
                        || (optional_endpoint && matches!(error.status, 403 | 404)) => {}
                Err(error) => return Err(error.into_studio()),
            }
        }
        Ok(out)
    }

    /// Tables with their constraints, which only the single-table call reports.
    /// Reads the default schema when one is set, or every user schema in the
    /// catalog up to [`MAX_KEY_LOOKUPS`].
    async fn keyed_tables(&self) -> StudioResult<(Vec<TableInfo>, bool)> {
        let pairs: Vec<(String, String)> = self
            .summaries(self.schema)
            .await?
            .into_iter()
            .filter(|(schema, _, kind)| {
                !schema.eq_ignore_ascii_case(INFORMATION_SCHEMA) && !is_view(kind)
            })
            .map(|(schema, name, _)| (schema, name))
            .collect();
        let cut_off = pairs.len() > MAX_KEY_LOOKUPS;
        let mut lookups = futures::stream::iter(pairs.into_iter().take(MAX_KEY_LOOKUPS))
            .map(|(schema, name)| async move { self.table(&schema, &name).await })
            .buffered(PARALLEL_CALLS);
        let mut out = Vec::new();
        while let Some(table) = lookups.next().await {
            match table {
                Ok(table) => out.extend(table),
                Err(StudioError::PermissionDenied(_)) => {}
                Err(error) => return Err(error),
            }
        }
        Ok((out, cut_off))
    }
}

fn cut_off_notice() -> DisplayMessage {
    DisplayMessage::new(
        "services.databricks.catalog.cut_off",
        format!(
            "This catalog is too large to read at once, or parts of it are closed to you. Completion knows the default schema and up to {MAX_BULK_TABLES} tables."
        ),
    )
    .with_arg("limit", MAX_BULK_TABLES.to_string())
}

pub(super) async fn answer(scope: &Scope<'_>, request: &CatalogRequest) -> StudioResult<Answer> {
    let mut notice = None;
    let rows = match request {
        CatalogRequest::ServerCapability => vec![vec![
            CellValue::Null,
            cell("Databricks SQL"),
            CellValue::Null,
            CellValue::Null,
            CellValue::Null,
            cell(scope.api.base_url().trim_start_matches("https://")),
            CellValue::Null,
        ]],
        CatalogRequest::WarehouseStatus => {
            let warehouse = super::fetch_warehouse(scope.api, scope.warehouse_id)
                .await
                .map_err(CallError::into_studio)?;
            warehouse_rows(&warehouse)
        }
        CatalogRequest::Catalogs => catalog_names(scope.api)
            .await
            .map_err(CallError::into_studio)?
            .iter()
            .map(|name| vec![cell(name), cell("ONLINE"), CellValue::Null])
            .collect(),
        CatalogRequest::Schemas => scope
            .schema_names()
            .await?
            .iter()
            .map(|name| vec![cell(name)])
            .collect(),
        CatalogRequest::SchemaCounts => {
            let mut counts: BTreeMap<String, i64> = scope
                .schema_names()
                .await?
                .into_iter()
                .map(|name| (name, 0))
                .collect();
            for (schema, _, _) in scope.summaries(None).await? {
                *counts.entry(schema).or_default() += 1;
            }
            counts
                .into_iter()
                .map(|(name, count)| vec![cell(&name), CellValue::I64(count)])
                .collect()
        }
        CatalogRequest::Tables { schema } => scope
            .summaries(schema.as_deref())
            .await?
            .iter()
            .filter(|(_, _, kind)| !is_view(kind))
            .map(|(schema, name, _)| dated_row(schema, name))
            .collect(),
        CatalogRequest::Views { schema } => scope
            .summaries(schema.as_deref())
            .await?
            .iter()
            .filter(|(_, _, kind)| is_view(kind))
            .map(|(schema, name, _)| dated_row(schema, name))
            .collect(),
        CatalogRequest::MaterializedViews { schema } => scope
            .summaries(schema.as_deref())
            .await?
            .iter()
            .filter(|(_, _, kind)| kind == "MATERIALIZED_VIEW")
            .map(|(schema, name, _)| vec![cell(schema), cell(name), flag(true)])
            .collect(),
        CatalogRequest::Functions { schema } => scope
            .functions(schema.as_deref())
            .await?
            .iter()
            .filter_map(function_row)
            .collect(),
        CatalogRequest::Volumes { schema } => scope
            .volumes(schema.as_deref(), false)
            .await?
            .iter()
            .filter_map(volume_row)
            .collect(),
        CatalogRequest::Models { schema } => scope
            .models(schema.as_deref(), false)
            .await?
            .iter()
            .filter_map(model_row)
            .collect(),
        CatalogRequest::Inventory { schema } => {
            let mut rows: Vec<Vec<CellValue>> = match schema {
                Some(schema) => scope
                    .tables_in(schema)
                    .await?
                    .iter()
                    .map(|t| {
                        vec![
                            cell(inventory_kind(&t.kind)),
                            cell(&t.schema),
                            cell(&t.name),
                            CellValue::Null,
                            CellValue::Null,
                            optional(t.created.as_deref()),
                            optional(t.updated.as_deref()),
                            optional(t.comment.as_deref()),
                        ]
                    })
                    .collect(),
                None => scope
                    .summaries(None)
                    .await?
                    .iter()
                    .map(|(schema, name, kind)| {
                        let mut row = vec![cell(inventory_kind(kind)), cell(schema), cell(name)];
                        row.resize(8, CellValue::Null);
                        row
                    })
                    .collect(),
            };
            for function in scope.functions(schema.as_deref()).await? {
                let (Some(schema), Some(name)) =
                    (text(&function, "schema_name"), text(&function, "name"))
                else {
                    continue;
                };
                rows.push(vec![
                    cell("FUNCTION"),
                    cell(schema),
                    cell(name),
                    CellValue::Null,
                    CellValue::Null,
                    optional(moment(&function, "created_at").as_deref()),
                    optional(moment(&function, "updated_at").as_deref()),
                    optional(text(&function, "comment")),
                ]);
            }
            for volume in scope.volumes(schema.as_deref(), true).await? {
                let (Some(schema), Some(name)) =
                    (text(&volume, "schema_name"), text(&volume, "name"))
                else {
                    continue;
                };
                rows.push(vec![
                    cell("VOLUME"),
                    cell(schema),
                    cell(name),
                    CellValue::Null,
                    CellValue::Null,
                    optional(moment(&volume, "created_at").as_deref()),
                    optional(moment(&volume, "updated_at").as_deref()),
                    optional(text(&volume, "comment")),
                ]);
            }
            for model in scope.models(schema.as_deref(), true).await? {
                let (Some(schema), Some(name)) =
                    (text(&model, "schema_name"), text(&model, "name"))
                else {
                    continue;
                };
                rows.push(vec![
                    cell("MODEL"),
                    cell(schema),
                    cell(name),
                    CellValue::Null,
                    CellValue::Null,
                    optional(moment(&model, "created_at").as_deref()),
                    optional(moment(&model, "updated_at").as_deref()),
                    optional(text(&model, "comment")),
                ]);
            }
            rows
        }
        CatalogRequest::Comments {
            schema,
            table,
            search,
        } => {
            let tables = match (schema, table) {
                (Some(schema), Some(table)) => Arc::new(Bulk {
                    tables: scope.table(schema, table).await?.into_iter().collect(),
                    cut_off: false,
                }),
                (Some(schema), None) => Arc::new(Bulk {
                    tables: scope.tables_in(schema).await?,
                    cut_off: false,
                }),
                (None, _) => scope.bulk().await?,
            };
            notice = tables.cut_off.then(cut_off_notice);
            let table = table.as_deref();
            tables
                .tables
                .iter()
                .filter(|t| table.is_none_or(|name| name.eq_ignore_ascii_case(&t.name)))
                .flat_map(|t| comment_rows(t, search.as_deref()))
                .collect()
        }
        CatalogRequest::Columns { schema, table } => {
            let table = match scope.table(schema, table).await? {
                Some(table) => table,
                None => {
                    return Err(StudioError::ObjectNotFound(format!("{schema}.{table}")));
                }
            };
            table.columns.iter().map(column_row).collect()
        }
        CatalogRequest::AllColumns => {
            let bulk = scope.bulk().await?;
            notice = bulk.cut_off.then(cut_off_notice);
            bulk.tables
                .iter()
                .flat_map(|t| {
                    t.columns.iter().map(|c| {
                        vec![
                            cell(&t.schema),
                            cell(&t.name),
                            cell(&c.name),
                            cell(&c.type_text),
                            flag(c.nullable),
                            flag(c.identity),
                        ]
                    })
                })
                .collect()
        }
        CatalogRequest::AllForeignKeys => {
            let catalog = scope.catalog()?.to_string();
            let (tables, _) = scope.keyed_tables().await?;
            tables
                .iter()
                .flat_map(|t| foreign_key_rows(t, &catalog))
                .collect()
        }
        CatalogRequest::AllPrimaryKeys => {
            let (tables, _) = scope.keyed_tables().await?;
            tables.iter().flat_map(primary_key_rows).collect()
        }
        CatalogRequest::FunctionParameters { schema, function } => scope
            .function(schema, function)
            .await?
            .map(|f| parameter_rows(&f))
            .unwrap_or_default(),
        CatalogRequest::DependentViews { schema, table } => {
            dependent_views(scope, schema, table).await?
        }
        CatalogRequest::Constraints { schema, table } => scope
            .table(schema, table)
            .await?
            .into_iter()
            .flat_map(|t| t.constraints)
            .map(|c| {
                let kind = match c.rule {
                    Rule::PrimaryKey(_) => "PRIMARY_KEY_CONSTRAINT",
                    Rule::ForeignKey { .. } => "FOREIGN_KEY_CONSTRAINT",
                    Rule::Check(_) => "CHECK_CONSTRAINT",
                    Rule::Named => "CONSTRAINT",
                };
                vec![cell(&c.name), cell(kind)]
            })
            .collect(),
        CatalogRequest::ConstraintDefinition {
            schema,
            table,
            name,
        } => scope
            .table(schema, table)
            .await?
            .into_iter()
            .flat_map(|t| t.constraints)
            .filter(|c| c.name.eq_ignore_ascii_case(name))
            .filter_map(|c| Some(vec![cell(&constraint_text(&c)?)]))
            .collect(),
        CatalogRequest::TableGeneral { schema, table } => scope
            .table(schema, table)
            .await?
            .map(|t| {
                vec![
                    cell(&t.schema),
                    cell(&t.name),
                    optional(t.created.as_deref()),
                    optional(t.updated.as_deref()),
                    CellValue::Null,
                ]
            })
            .into_iter()
            .collect(),
        CatalogRequest::CatalogGeneral { catalog } => {
            let value = get_item(scope.api, "catalogs", &[catalog])
                .await
                .map_err(CallError::into_studio)?;
            vec![vec![
                cell(text(&value, "name").unwrap_or(catalog)),
                cell("ONLINE"),
                CellValue::Null,
                CellValue::Null,
                CellValue::Null,
                optional(moment(&value, "created_at").as_deref()),
                CellValue::Null,
                optional(text(&value, "owner")),
            ]]
        }
        CatalogRequest::ColumnGeneral {
            schema,
            table,
            column,
        } => scope
            .table(schema, table)
            .await?
            .iter()
            .flat_map(|t| t.columns.iter().enumerate().map(move |(at, c)| (t, at, c)))
            .filter(|(_, _, c)| c.name.eq_ignore_ascii_case(column))
            .map(|(t, at, c)| {
                vec![
                    cell(&t.schema),
                    cell(&t.name),
                    cell(&c.name),
                    CellValue::I64(at as i64 + 1),
                    cell(&c.type_text),
                    CellValue::I64(-1),
                    CellValue::I64(0),
                    CellValue::I64(0),
                    flag(c.nullable),
                    optional(c.default.as_deref()),
                    flag(c.identity),
                    flag(c.generated),
                    CellValue::Null,
                ]
            })
            .collect(),
        CatalogRequest::ObjectGeneral { schema, object } => {
            if let Some(t) = scope.table(schema, object).await? {
                vec![vec![
                    cell(&t.schema),
                    cell(&t.name),
                    cell(&t.kind.replace('_', " ")),
                    optional(t.created.as_deref()),
                    optional(t.updated.as_deref()),
                ]]
            } else if let Some(f) = scope.function(schema, object).await? {
                vec![vec![
                    optional(text(&f, "schema_name")),
                    optional(text(&f, "name")),
                    cell("FUNCTION"),
                    optional(moment(&f, "created_at").as_deref()),
                    optional(moment(&f, "updated_at").as_deref()),
                ]]
            } else if let Some(v) = scope.volume(schema, object).await? {
                vec![vec![
                    optional(text(&v, "schema_name")),
                    optional(text(&v, "name")),
                    cell("VOLUME"),
                    optional(moment(&v, "created_at").as_deref()),
                    optional(moment(&v, "updated_at").as_deref()),
                ]]
            } else {
                scope
                    .model(schema, object)
                    .await?
                    .map(|m| {
                        vec![
                            optional(text(&m, "schema_name")),
                            optional(text(&m, "name")),
                            cell("MODEL"),
                            optional(moment(&m, "created_at").as_deref()),
                            optional(moment(&m, "updated_at").as_deref()),
                        ]
                    })
                    .into_iter()
                    .collect()
            }
        }
        CatalogRequest::ColumnDefaults { schema, table } => scope
            .table(schema, table)
            .await?
            .into_iter()
            .flat_map(|t| t.columns)
            .filter_map(|c| Some(vec![cell(&c.name), cell(&c.default?), CellValue::Null]))
            .collect(),
        CatalogRequest::Definition { schema, object } => {
            let catalog = scope.catalog()?;
            let text = if let Some(table) = scope.table(schema, object).await? {
                Some(table_definition(catalog, &table))
            } else if let Some(function) = scope.function(schema, object).await? {
                Some(function_definition(catalog, &function))
            } else {
                scope
                    .volume(schema, object)
                    .await?
                    .map(|v| volume_definition(catalog, &v))
            };
            text.map(|t| vec![cell(&t)]).into_iter().collect()
        }
        CatalogRequest::Empty { .. } => Vec::new(),
    };
    Ok(Answer {
        columns: request.columns(),
        rows,
        notice,
    })
}

fn dated_row(schema: &str, name: &str) -> Vec<CellValue> {
    vec![cell(schema), cell(name), CellValue::Null, CellValue::Null]
}

fn column_row(column: &ColumnInfo) -> Vec<CellValue> {
    vec![
        cell(&column.name),
        // The full type text already holds the length and precision.
        cell(&column.type_text),
        CellValue::I64(-1),
        CellValue::I64(0),
        CellValue::I64(0),
        flag(column.nullable),
        flag(column.identity),
        flag(column.generated),
        flag(column.identity_always),
    ]
}

fn warehouse_rows(warehouse: &Warehouse) -> Vec<Vec<CellValue>> {
    let yes_no = |value: Option<bool>| value.map(|v| if v { "yes" } else { "no" }.to_string());
    let number = |value: Option<u64>| value.map(|v| v.to_string());
    [
        ("name", Some(warehouse.name.clone())),
        ("id", Some(warehouse.id.clone())),
        ("state", Some(warehouse.state.code().to_string())),
        ("size", warehouse.size.clone()),
        ("type", warehouse.kind.clone()),
        ("running clusters", number(warehouse.clusters)),
        ("minimum clusters", number(warehouse.min_clusters)),
        ("maximum clusters", number(warehouse.max_clusters)),
        ("auto stop (minutes)", number(warehouse.auto_stop_minutes)),
        ("serverless", yes_no(warehouse.serverless)),
        ("photon", yes_no(warehouse.photon)),
        ("health", warehouse.health.clone()),
    ]
    .into_iter()
    .filter_map(|(name, value)| Some(vec![cell(name), cell(&value?), cell("SQL warehouse")]))
    .collect()
}

fn function_row(function: &Value) -> Option<Vec<CellValue>> {
    let kind = if text(function, "data_type") == Some("TABLE_TYPE") {
        "TF"
    } else {
        "FN"
    };
    Some(vec![
        cell(text(function, "schema_name")?),
        cell(text(function, "name")?),
        cell(kind),
        optional(moment(function, "created_at").as_deref()),
        optional(moment(function, "updated_at").as_deref()),
    ])
}

fn volume_row(volume: &Value) -> Option<Vec<CellValue>> {
    Some(vec![
        cell(text(volume, "schema_name")?),
        cell(text(volume, "name")?),
        optional(text(volume, "volume_type")),
        optional(text(volume, "storage_location")),
        optional(moment(volume, "created_at").as_deref()),
        optional(moment(volume, "updated_at").as_deref()),
        optional(text(volume, "comment")),
    ])
}

fn model_row(model: &Value) -> Option<Vec<CellValue>> {
    Some(vec![
        cell(text(model, "schema_name")?),
        cell(text(model, "name")?),
        optional(moment(model, "created_at").as_deref()),
        optional(moment(model, "updated_at").as_deref()),
        optional(text(model, "comment")),
    ])
}

fn volume_definition(catalog: &str, volume: &Value) -> String {
    let part = |field: &str| text(volume, field).unwrap_or_default();
    let name = [catalog, part("schema_name"), part("name")]
        .map(quoted)
        .join(".");
    let external = if part("volume_type").eq_ignore_ascii_case("EXTERNAL") {
        "EXTERNAL "
    } else {
        ""
    };
    let mut out = format!("{REBUILT}CREATE {external}VOLUME {name}");
    if !external.is_empty()
        && let Some(location) = text(volume, "storage_location")
    {
        out.push_str(&format!("\nLOCATION {}", sql_string(location)));
    }
    if let Some(comment) = text(volume, "comment") {
        out.push_str(&format!("\nCOMMENT {}", sql_string(comment)));
    }
    out.push_str(";\n");
    out
}

fn parameters<'a>(function: &'a Value, field: &str) -> Vec<&'a Value> {
    let mut parameters: Vec<&Value> = function
        .get(field)
        .and_then(|p| p.get("parameters"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .collect();
    parameters.sort_by_key(|p| p.get("position").and_then(uint));
    parameters
}

fn parameter_rows(function: &Value) -> Vec<Vec<CellValue>> {
    parameters(function, "input_params")
        .into_iter()
        .map(|p| {
            vec![
                optional(text(p, "name")),
                optional(text(p, "type_text")),
                CellValue::I64(-1),
                CellValue::I64(0),
                CellValue::I64(0),
                flag(false),
                flag(text(p, "parameter_default").is_some()),
            ]
        })
        .collect()
}

fn comment_rows(table: &TableInfo, search: Option<&str>) -> Vec<Vec<CellValue>> {
    let search = search.map(str::to_lowercase);
    let own = table.comment.as_deref().map(|c| ("", c));
    let columns = table
        .columns
        .iter()
        .filter_map(|c| Some((c.name.as_str(), c.comment.as_deref()?)));
    own.into_iter()
        .chain(columns)
        .filter(|(_, comment)| {
            search
                .as_deref()
                .is_none_or(|s| comment.to_lowercase().contains(s))
        })
        .map(|(column, comment)| {
            vec![
                cell(&table.schema),
                cell(&table.name),
                cell(column),
                cell(comment),
            ]
        })
        .collect()
}

fn primary_key_rows(table: &TableInfo) -> Vec<Vec<CellValue>> {
    table
        .constraints
        .iter()
        .filter_map(|c| match &c.rule {
            Rule::PrimaryKey(columns) => Some(columns),
            _ => None,
        })
        .flatten()
        .enumerate()
        .map(|(at, column)| {
            vec![
                cell(&table.schema),
                cell(&table.name),
                cell(column),
                CellValue::I64(at as i64 + 1),
            ]
        })
        .collect()
}

/// Keys into other catalogs are left out: the row shape has no place for the
/// catalog, so they would point at the wrong table.
fn foreign_key_rows(table: &TableInfo, catalog: &str) -> Vec<Vec<CellValue>> {
    let mut rows = Vec::new();
    for constraint in &table.constraints {
        let Rule::ForeignKey {
            columns,
            parent,
            parent_columns,
        } = &constraint.rule
        else {
            continue;
        };
        let Some((in_catalog, to_schema, to_table)) = split_full_name(parent) else {
            continue;
        };
        if !in_catalog.eq_ignore_ascii_case(catalog) {
            continue;
        }
        for (from, to) in columns.iter().zip(parent_columns) {
            rows.push(vec![
                cell(&constraint.name),
                cell(&table.schema),
                cell(&table.name),
                cell(from),
                cell(to_schema),
                cell(to_table),
                cell(to),
            ]);
        }
    }
    rows
}

/// Views of the same schema that read the table. The list call gives only
/// their text, so a match there is confirmed against the dependencies the
/// single-view call reports.
async fn dependent_views(
    scope: &Scope<'_>,
    schema: &str,
    table: &str,
) -> StudioResult<Vec<Vec<CellValue>>> {
    const MAX_CANDIDATES: usize = 50;
    let catalog = scope.catalog()?;
    let wanted = format!("{catalog}.{schema}.{table}").to_lowercase();
    let needle = table.to_lowercase();
    let mut rows = Vec::new();
    let candidates = scope.tables_in(schema).await?.into_iter().filter(|t| {
        is_view(&t.kind)
            && t.view_definition
                .as_deref()
                .is_some_and(|d| d.to_lowercase().contains(&needle))
    });
    for view in candidates.take(MAX_CANDIDATES) {
        let Ok(value) = get_item(scope.api, "tables", &[catalog, schema, &view.name]).await else {
            continue;
        };
        if depends_on(&value, &wanted) {
            rows.push(vec![
                cell(&view.schema),
                cell(&view.name),
                flag(view.kind == "MATERIALIZED_VIEW"),
                optional(view.view_definition.as_deref()),
            ]);
        }
    }
    Ok(rows)
}

fn depends_on(view: &Value, full_name: &str) -> bool {
    view.get("view_dependencies")
        .and_then(|d| d.get("dependencies"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|d| text(d.get("table")?, "table_full_name"))
        .any(|name| name.to_lowercase() == full_name)
}

fn name_list(names: &[String]) -> String {
    let names: Vec<String> = names.iter().map(|n| quoted(n)).collect();
    names.join(", ")
}

fn constraint_text(constraint: &Constraint) -> Option<String> {
    Some(match &constraint.rule {
        Rule::PrimaryKey(columns) => format!("PRIMARY KEY ({})", name_list(columns)),
        Rule::ForeignKey {
            columns,
            parent,
            parent_columns,
        } => {
            let parent: Vec<String> = parent.split('.').map(quoted).collect();
            format!(
                "FOREIGN KEY ({}) REFERENCES {} ({})",
                name_list(columns),
                parent.join("."),
                name_list(parent_columns)
            )
        }
        Rule::Check(expression) => format!("CHECK ({expression})"),
        Rule::Named => return None,
    })
}

/// Says that the text below is not the original.
const REBUILT: &str =
    "-- Rebuilt by SQLLY from Unity Catalog. Run SHOW CREATE TABLE for the server's own text.\n";

fn table_definition(catalog: &str, table: &TableInfo) -> String {
    let name = [catalog, &table.schema, &table.name].map(quoted).join(".");
    let missing =
        "-- Databricks did not return this definition. You may need more permissions to see it.\n";
    if is_view(&table.kind) {
        let Some(definition) = table.view_definition.as_deref() else {
            return missing.to_string();
        };
        let definition = definition.trim_end();
        return match table.kind.as_str() {
            "MATERIALIZED_VIEW" => {
                format!("{REBUILT}CREATE OR REPLACE MATERIALIZED VIEW {name} AS\n{definition}\n")
            }
            "METRIC_VIEW" => format!(
                "{REBUILT}CREATE OR REPLACE VIEW {name}\nWITH METRICS\nLANGUAGE YAML\nAS $$\n{definition}\n$$\n"
            ),
            _ => format!("{REBUILT}CREATE OR REPLACE VIEW {name} AS\n{definition}\n"),
        };
    }
    if let ("STREAMING_TABLE", Some(definition)) =
        (table.kind.as_str(), table.view_definition.as_deref())
    {
        return format!(
            "{REBUILT}CREATE OR REFRESH STREAMING TABLE {name} AS\n{}\n",
            definition.trim_end()
        );
    }
    let mut lines: Vec<String> = table
        .columns
        .iter()
        .map(|c| {
            let mut line = format!("  {} {}", quoted(&c.name), c.type_text);
            if !c.nullable {
                line.push_str(" NOT NULL");
            }
            if let Some(default) = &c.default {
                line.push_str(&format!(" DEFAULT {default}"));
            }
            if let Some(comment) = &c.comment {
                line.push_str(&format!(" COMMENT {}", sql_string(comment)));
            }
            line
        })
        .collect();
    lines.extend(table.constraints.iter().filter_map(|c| {
        // A CHECK is added by ALTER TABLE, never inside CREATE TABLE.
        if matches!(c.rule, Rule::Check(_)) {
            return None;
        }
        Some(format!(
            "  CONSTRAINT {} {}",
            quoted(&c.name),
            constraint_text(c)?
        ))
    }));
    let mut out = format!("{REBUILT}CREATE TABLE {name} (\n{}\n)", lines.join(",\n"));
    if let Some(format) = &table.format {
        out.push_str(&format!("\nUSING {format}"));
    }
    if let Some(comment) = &table.comment {
        out.push_str(&format!("\nCOMMENT {}", sql_string(comment)));
    }
    if let (true, Some(location)) = (table.kind == "EXTERNAL", &table.location) {
        out.push_str(&format!("\nLOCATION {}", sql_string(location)));
    }
    out.push_str(";\n");
    for constraint in &table.constraints {
        if let Rule::Check(expression) = &constraint.rule {
            out.push_str(&format!(
                "ALTER TABLE {name} ADD CONSTRAINT {} CHECK ({expression});\n",
                quoted(&constraint.name)
            ));
        }
    }
    out
}

fn function_definition(catalog: &str, function: &Value) -> String {
    let part = |field: &str| text(function, field).unwrap_or_default();
    let name = [catalog, part("schema_name"), part("name")]
        .map(quoted)
        .join(".");
    let list = |field: &str| {
        let parameters: Vec<String> = parameters(function, field)
            .into_iter()
            .map(|p| {
                let mut out = format!(
                    "{} {}",
                    quoted(text(p, "name").unwrap_or_default()),
                    text(p, "type_text").unwrap_or_default()
                );
                if let Some(default) = text(p, "parameter_default") {
                    out.push_str(&format!(" DEFAULT {default}"));
                }
                out
            })
            .collect();
        parameters.join(", ")
    };
    let returns = if part("data_type") == "TABLE_TYPE" {
        format!("TABLE ({})", list("return_params"))
    } else {
        part("full_data_type").to_string()
    };
    let Some(body) = text(function, "routine_definition") else {
        return "-- Databricks did not return this function's body. You may need more permissions to see it.\n"
            .to_string();
    };
    let body = if part("routine_body") == "EXTERNAL" {
        format!(
            "LANGUAGE {}\nAS $$\n{}\n$$",
            text(function, "external_language").unwrap_or("PYTHON"),
            body.trim_matches('\n')
        )
    } else {
        format!("RETURN {}", body.trim())
    };
    format!(
        "{REBUILT}CREATE OR REPLACE FUNCTION {name}({})\nRETURNS {returns}\n{body}\n",
        list("input_params")
    )
}

/// The API's list of warehouses, for the connection form.
pub(super) async fn warehouses(api: &Api) -> Result<Vec<Warehouse>, CallError> {
    let reply = api.get(api::WAREHOUSES, &[]).await?;
    let value = parse_json(&reply).map_err(|e| CallError::Unusable(e.0))?;
    let mut out: Vec<Warehouse> = value
        .get("warehouses")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(api::parse_warehouse)
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn orders() -> TableInfo {
        parse_table(&json!({
            "name": "orders", "schema_name": "sales", "catalog_name": "main",
            "table_type": "EXTERNAL", "data_source_format": "DELTA",
            "storage_location": "s3://b/o", "comment": "it's",
            "created_at": 1_700_000_000_000u64,
            "columns": [
                {"name": "b", "type_text": "decimal(10,2)", "position": 1, "nullable": true,
                 "type_json": "{\"name\":\"b\",\"metadata\":{\"CURRENT_DEFAULT\":\"0\"}}"},
                {"name": "id", "type_text": "bigint", "position": 0, "nullable": false,
                 "type_json": "{\"metadata\":{\"delta.identity.start\":1}}", "comment": "Key"}
            ],
            "properties": {"delta.constraints.positive": "b > 0", "x": "y"},
            "table_constraints": [
                {"primary_key_constraint": {"name": "pk", "child_columns": ["id"]}},
                {"foreign_key_constraint": {"name": "fk", "child_columns": ["b"],
                    "parent_table": "main.sales.p", "parent_columns": ["q"]}},
                {"foreign_key_constraint": {"name": "far", "child_columns": ["b"],
                    "parent_table": "other.sales.p", "parent_columns": ["q"]}}
            ]
        }))
        .unwrap()
    }

    #[test]
    fn a_table_is_read_in_column_order_with_its_constraints() {
        let table = orders();
        assert_eq!(table.created.as_deref(), Some("2023-11-14 22:13:20"));
        assert_eq!(table.columns[0].name, "id");
        assert!(table.columns[0].identity && !table.columns[0].nullable);
        assert!(table.columns[0].identity_always);
        let by_default = parse_column(&json!({
            "name": "id", "type_text": "bigint",
            "type_json": "{\"metadata\":{\"delta.identity.start\":1,\"delta.identity.allowExplicitInsert\":true}}"
        }));
        assert!(by_default.identity && !by_default.identity_always);
        assert_eq!(table.columns[1].default.as_deref(), Some("0"));
        assert_eq!(
            primary_key_rows(&table),
            [vec![
                cell("sales"),
                cell("orders"),
                cell("id"),
                CellValue::I64(1)
            ]]
        );
        let keys = foreign_key_rows(&table, "main");
        assert_eq!(keys.len(), 1, "the key into another catalog is left out");
        assert_eq!(keys[0][0], cell("fk"));
        assert_eq!(comment_rows(&table, None).len(), 2);
        assert_eq!(comment_rows(&table, Some("KEY")).len(), 1);
    }

    #[test]
    fn rebuilt_definitions_say_so_and_quote_names() {
        let text = table_definition("main", &orders());
        assert!(text.starts_with("-- Rebuilt by SQLLY"), "{text}");
        for part in [
            "CREATE TABLE `main`.`sales`.`orders` (",
            "  `id` bigint NOT NULL COMMENT 'Key',",
            "  `b` decimal(10,2) DEFAULT 0,",
            "  CONSTRAINT `pk` PRIMARY KEY (`id`),",
            "USING DELTA\nCOMMENT 'it\\'s'\nLOCATION 's3://b/o';",
            "ADD CONSTRAINT `positive` CHECK (b > 0);",
        ] {
            assert!(text.contains(part), "{part}\n---\n{text}");
        }
        let function = json!({
            "schema_name": "s", "name": "f", "data_type": "INT", "full_data_type": "INT",
            "routine_body": "SQL", "routine_definition": "x + 1",
            "input_params": {"parameters": [
                {"name": "x", "type_text": "int", "position": 0, "parameter_default": "1"}]}
        });
        assert!(
            function_definition("main", &function).ends_with(
                "CREATE OR REPLACE FUNCTION `main`.`s`.`f`(`x` int DEFAULT 1)\nRETURNS INT\nRETURN x + 1\n"
            )
        );
        assert_eq!(parameter_rows(&function)[0][6], flag(true));
    }

    #[test]
    fn a_view_without_text_is_not_invented() {
        let view = TableInfo {
            kind: "VIEW".into(),
            ..TableInfo::default()
        };
        assert!(!table_definition("main", &view).contains("CREATE"));
    }
}
