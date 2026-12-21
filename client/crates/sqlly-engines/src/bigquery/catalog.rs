//! Catalog answers from the free list and get calls.
//!
//! Nothing here starts a job. Column lists for a whole project need one call
//! per table, so they are capped (with a note saying so) and kept for a few
//! seconds, because autocomplete asks for columns and keys one after another.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use futures::StreamExt;
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlly_core::{CellValue, MaterializedResultSet, ResultColumn, StudioError, StudioResult};
use sqlly_intel::metadata::bigquery_dialect::CatalogRequest;

use super::client::BigQueryClient;
use super::decode::{Field, schema_fields};
use super::job::int;
use super::request::{self, ApiRequest};

/// Calls in flight at once; the service allows 100 a second per user.
const CONCURRENCY: usize = 8;

/// Tables whose columns are read for a whole-project request.
const MAX_BULK_TABLES: usize = 500;

/// Datasets listed for a whole-project request.
const MAX_BULK_DATASETS: usize = 200;

const MAX_PAGES: usize = 200;

const CACHE_TTL: Duration = Duration::from_secs(30);
const MAX_CACHED_TABLES: usize = 5_000;

#[derive(Debug, Default)]
pub(super) struct Answer {
    pub(super) set: MaterializedResultSet,
    /// What the user should know about how complete the answer is.
    pub(super) notes: Vec<String>,
}

pub(super) struct Listed {
    pub(super) items: Vec<Value>,
    pub(super) unreachable: Vec<String>,
    pub(super) truncated: bool,
}

type Row = Vec<CellValue>;

fn text(value: impl Into<String>) -> CellValue {
    CellValue::String(value.into())
}

fn optional(value: Option<&str>) -> CellValue {
    value
        .filter(|v| !v.is_empty())
        .map_or(CellValue::Null, text)
}

fn number(value: Option<u64>) -> CellValue {
    value
        .and_then(|n| i64::try_from(n).ok())
        .map_or(CellValue::Null, CellValue::I64)
}

/// Epoch milliseconds as `YYYY-MM-DD HH:MM:SS` (UTC).
fn date(value: &Value) -> CellValue {
    int(value)
        .and_then(|ms| i64::try_from(ms).ok())
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map_or(CellValue::Null, |at| {
            text(at.format("%Y-%m-%d %H:%M:%S").to_string())
        })
}

/// Every page of a list call.
pub(super) async fn list_all(
    client: &BigQueryClient,
    first: &ApiRequest,
    items_key: &str,
) -> StudioResult<Listed> {
    let mut listed = Listed {
        items: Vec::new(),
        unreachable: Vec::new(),
        truncated: false,
    };
    let mut tokens = HashSet::new();
    let mut request = first.clone();
    for _ in 0..MAX_PAGES {
        let mut page = client.read(&request).await?;
        if let Some(Value::Array(items)) = page.get_mut(items_key).map(Value::take) {
            listed.items.extend(items);
        }
        for place in page["unreachable"].as_array().into_iter().flatten() {
            listed
                .unreachable
                .extend(place.as_str().map(str::to_string));
        }
        match super::next_token(&page, "nextPageToken") {
            None => return Ok(listed),
            // A repeated token would list the same page for ever.
            Some(token) if !tokens.insert(token.clone()) => break,
            Some(token) => request = first.next_page(&token),
        }
    }
    listed.truncated = true;
    Ok(listed)
}

/// Project names and notes. Listing is best effort: a service account often
/// may query a project it may not list.
pub(super) async fn projects(client: &BigQueryClient) -> StudioResult<(Vec<String>, Vec<String>)> {
    let mut names = vec![
        client.spec.data_project.clone(),
        client.spec.billing_project.clone(),
    ];
    names.extend(client.extra_projects.iter().cloned());
    let mut notes = Vec::new();
    match list_all(client, &request::list_projects(), "projects").await {
        Ok(listed) => {
            let mut found: Vec<String> = listed
                .items
                .iter()
                .filter_map(|p| p["projectReference"]["projectId"].as_str())
                .map(str::to_string)
                .collect();
            found.sort();
            names.extend(found);
        }
        Err(StudioError::PermissionDenied(reason)) => {
            notes.push(format!("Other projects could not be listed: {reason}"));
        }
        Err(error) => return Err(error),
    }
    let mut seen = HashSet::new();
    names.retain(|name| !name.is_empty() && seen.insert(name.clone()));
    Ok((names, notes))
}

/// One entry of a dataset's table list.
#[derive(Debug, Clone, PartialEq)]
struct TableEntry {
    dataset: String,
    /// `events_*` for a set of date shards.
    name: String,
    /// The table to ask for details: the newest shard of a set.
    detail: String,
    kind: String,
    created: Value,
}

impl TableEntry {
    fn is_view(&self) -> bool {
        self.kind == "VIEW"
    }

    fn is_materialized_view(&self) -> bool {
        self.kind == "MATERIALIZED_VIEW"
    }

    fn is_external(&self) -> bool {
        self.kind == "EXTERNAL"
    }

    fn is_snapshot(&self) -> bool {
        self.kind == "SNAPSHOT"
    }

    fn is_clone(&self) -> bool {
        self.kind == "CLONE"
    }

    fn is_table(&self) -> bool {
        !(self.is_view() || self.is_materialized_view() || self.is_external())
    }
}

/// `events_20240131` → `events_`.
fn shard_prefix(name: &str) -> Option<&str> {
    let split = name.len().checked_sub(8)?;
    let (prefix, day) = (name.get(..split)?, name.get(split..)?);
    let is_day = day.bytes().all(|b| b.is_ascii_digit())
        && chrono::NaiveDate::parse_from_str(day, "%Y%m%d").is_ok();
    (prefix.len() > 1 && prefix.ends_with('_') && is_day).then_some(prefix)
}

/// Read a table list, showing each set of two or more date shards as one
/// `prefix_*` table. An analytics export has one table a day, for years.
fn table_entries(dataset: &str, items: &[Value]) -> Vec<TableEntry> {
    let entries: Vec<TableEntry> = items
        .iter()
        .filter_map(|item| {
            let name = item["tableReference"]["tableId"].as_str()?;
            Some(TableEntry {
                dataset: dataset.to_string(),
                name: name.to_string(),
                detail: name.to_string(),
                kind: item["type"].as_str().unwrap_or("TABLE").to_string(),
                created: item["creationTime"].clone(),
            })
        })
        .collect();
    let mut shards: BTreeMap<String, Vec<TableEntry>> = BTreeMap::new();
    let mut out = Vec::new();
    for entry in entries {
        match shard_prefix(&entry.name).filter(|_| entry.kind == "TABLE") {
            Some(prefix) => shards.entry(prefix.to_string()).or_default().push(entry),
            None => out.push(entry),
        }
    }
    for (prefix, mut set) in shards {
        set.sort_by(|a, b| a.name.cmp(&b.name));
        match set.pop() {
            Some(newest) if !set.is_empty() => out.push(TableEntry {
                name: format!("{prefix}*"),
                ..newest
            }),
            Some(single) => out.push(single),
            None => {}
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

struct Catalog<'a> {
    client: &'a BigQueryClient,
    notes: Vec<String>,
}

impl Catalog<'_> {
    fn project(&self) -> &str {
        &self.client.spec.data_project
    }

    async fn datasets_with_location(&mut self) -> StudioResult<Vec<(String, Option<String>)>> {
        let listed = list_all(
            self.client,
            &request::list_datasets(self.project()),
            "datasets",
        )
        .await?;
        if !listed.unreachable.is_empty() {
            self.notes.push(format!(
                "BigQuery could not reach these locations, so their datasets are missing: {}",
                listed.unreachable.join(", ")
            ));
        }
        if listed.truncated {
            self.notes
                .push("The list of datasets is incomplete.".to_string());
        }
        let mut items: Vec<(String, Option<String>)> = listed
            .items
            .iter()
            .filter_map(|d| {
                let id = d["datasetReference"]["datasetId"].as_str()?;
                let location = d["location"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                Some((id.to_string(), location))
            })
            .collect();
        items.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(items)
    }

    async fn datasets(&mut self) -> StudioResult<Vec<String>> {
        Ok(self
            .datasets_with_location()
            .await?
            .into_iter()
            .map(|(name, _)| name)
            .collect())
    }

    /// The datasets a request covers: the named one, or the project's, with
    /// the default dataset first so a cap never drops it.
    async fn scope(&mut self, dataset: Option<&str>) -> StudioResult<Vec<String>> {
        if let Some(dataset) = dataset {
            return Ok(vec![dataset.to_string()]);
        }
        let mut names = self.datasets().await?;
        if let Some(default) = &self.client.spec.default_dataset {
            let (project, default) =
                request::split_dataset(default, &self.client.spec.data_project);
            if project == self.client.spec.data_project {
                names.sort_by_key(|name| name != default);
            }
        }
        if names.len() > MAX_BULK_DATASETS {
            self.notes.push(format!(
                "Only the first {MAX_BULK_DATASETS} of {} datasets were read.",
                names.len()
            ));
            names.truncate(MAX_BULK_DATASETS);
        }
        Ok(names)
    }

    /// One list call per dataset. With several datasets, one that refuses is
    /// noted and skipped.
    async fn list_each(
        &mut self,
        datasets: Vec<String>,
        items_key: &'static str,
        request_for: fn(&str, &str) -> ApiRequest,
    ) -> StudioResult<Vec<(String, Vec<Value>)>> {
        let single = datasets.len() == 1;
        let client = self.client;
        let answers: Vec<(String, StudioResult<Listed>)> = futures::stream::iter(datasets)
            .map(|dataset| async move {
                let request = request_for(&client.spec.data_project, &dataset);
                let listed = list_all(client, &request, items_key).await;
                (dataset, listed)
            })
            .buffered(CONCURRENCY)
            .collect()
            .await;
        let mut out = Vec::new();
        for (dataset, answer) in answers {
            match answer {
                Ok(listed) => {
                    if listed.truncated {
                        self.notes
                            .push(format!("The list for dataset {dataset} is incomplete."));
                    }
                    out.push((dataset, listed.items));
                }
                Err(error) if single || stops_everything(&error) => return Err(error),
                Err(error) => self
                    .notes
                    .push(format!("Dataset {dataset} was skipped: {error}")),
            }
        }
        Ok(out)
    }

    async fn tables(&mut self, dataset: Option<&str>) -> StudioResult<Vec<TableEntry>> {
        let datasets = self.scope(dataset).await?;
        let lists = self
            .list_each(datasets, "tables", request::list_tables)
            .await?;
        Ok(lists
            .iter()
            .flat_map(|(dataset, items)| table_entries(dataset, items))
            .collect())
    }

    async fn routines(&mut self, dataset: Option<&str>) -> StudioResult<Vec<(String, Value)>> {
        let datasets = self.scope(dataset).await?;
        let lists = self
            .list_each(datasets, "routines", request::list_routines)
            .await?;
        Ok(lists
            .into_iter()
            .flat_map(|(dataset, items)| items.into_iter().map(move |item| (dataset.clone(), item)))
            .collect())
    }

    async fn models(&mut self, dataset: Option<&str>) -> StudioResult<Vec<(String, Value)>> {
        let datasets = self.scope(dataset).await?;
        let lists = self
            .list_each(datasets, "models", request::list_models)
            .await?;
        Ok(lists
            .into_iter()
            .flat_map(|(dataset, items)| items.into_iter().map(move |item| (dataset.clone(), item)))
            .collect())
    }

    /// The table to ask the API for: a `prefix_*` name means its newest shard.
    async fn detail_name(&mut self, dataset: &str, table: &str) -> StudioResult<String> {
        if !table.ends_with("_*") {
            return Ok(table.to_string());
        }
        let found = self.tables(Some(dataset)).await?;
        Ok(found
            .into_iter()
            .find(|entry| entry.name == table)
            .map_or_else(|| table.to_string(), |entry| entry.detail))
    }

    async fn table(
        &mut self,
        dataset: &str,
        table: &str,
        with_storage: bool,
    ) -> StudioResult<Value> {
        let name = self.detail_name(dataset, table).await?;
        let request = request::get_table(self.project(), dataset, &name, with_storage);
        self.client.read(&request).await
    }

    /// Every table's details, capped and cached.
    async fn bulk(&mut self) -> StudioResult<Vec<(TableEntry, Value)>> {
        let mut tables = self.tables(None).await?;
        if tables.len() > MAX_BULK_TABLES {
            self.notes.push(format!(
                "Columns and keys were read for the first {MAX_BULK_TABLES} of {} tables. Set a default dataset to have its tables read first.",
                tables.len()
            ));
            tables.truncate(MAX_BULK_TABLES);
        }
        let client = self.client;
        let answers: Vec<(TableEntry, StudioResult<Value>)> = futures::stream::iter(tables)
            .map(|entry| async move {
                let request = request::get_table(
                    &client.spec.data_project,
                    &entry.dataset,
                    &entry.detail,
                    false,
                );
                let details = read_cached(client, &request).await;
                (entry, details)
            })
            .buffered(CONCURRENCY)
            .collect()
            .await;
        let mut out = Vec::new();
        let mut skipped = 0usize;
        for (entry, details) in answers {
            match details {
                Ok(details) => out.push((entry, details)),
                Err(error) if stops_everything(&error) => return Err(error),
                // Dropped since it was listed, or not readable.
                Err(_) => skipped += 1,
            }
        }
        if skipped > 0 {
            self.notes
                .push(format!("{skipped} tables could not be read."));
        }
        Ok(out)
    }

    async fn rows(&mut self, request: &CatalogRequest) -> StudioResult<Vec<Row>> {
        Ok(match request {
            CatalogRequest::Empty { .. } => Vec::new(),
            CatalogRequest::ServerCapability => vec![vec![
                text("REST v2"),
                text("Google BigQuery"),
                CellValue::Null,
                CellValue::Null,
                CellValue::Null,
                CellValue::Null,
                CellValue::Null,
            ]],
            CatalogRequest::Projects => {
                let (names, notes) = projects(self.client).await?;
                self.notes.extend(notes);
                names
                    .into_iter()
                    .map(|name| vec![text(name), text("ONLINE"), CellValue::Null])
                    .collect()
            }
            CatalogRequest::Datasets => self
                .datasets()
                .await?
                .into_iter()
                .map(|name| vec![text(name)])
                .collect(),
            CatalogRequest::DatasetLocations => self
                .datasets_with_location()
                .await?
                .into_iter()
                .map(|(name, location)| vec![text(name), optional(location.as_deref())])
                .collect(),
            CatalogRequest::DatasetGeneral { dataset } => {
                let request = request::get_dataset(self.project(), dataset);
                let details = self.client.read(&request).await?;
                vec![vec![
                    text(dataset.as_str()),
                    optional(details["location"].as_str()),
                    optional(details["description"].as_str()),
                    date(&details["creationTime"]),
                    date(&details["lastModifiedTime"]),
                    number(int(&details["defaultTableExpirationMs"])),
                    number(int(&details["defaultPartitionExpirationMs"])),
                ]]
            }
            // Counting would list every dataset's tables; unknown is NULL.
            CatalogRequest::DatasetCounts => self
                .datasets()
                .await?
                .into_iter()
                .map(|name| vec![text(name), CellValue::Null])
                .collect(),
            CatalogRequest::Tables { dataset } => {
                self.listed(dataset.as_deref(), TableEntry::is_table)
                    .await?
            }
            CatalogRequest::Views { dataset } => {
                self.listed(dataset.as_deref(), TableEntry::is_view).await?
            }
            CatalogRequest::ExternalTables { dataset } => {
                self.listed(dataset.as_deref(), TableEntry::is_external)
                    .await?
            }
            CatalogRequest::MaterializedViews { dataset } => self
                .tables(dataset.as_deref())
                .await?
                .into_iter()
                .filter(TableEntry::is_materialized_view)
                .map(|t| vec![text(t.dataset), text(t.name), CellValue::Null])
                .collect(),
            CatalogRequest::Routines { dataset } => self
                .routines(dataset.as_deref())
                .await?
                .iter()
                .map(|(dataset, routine)| {
                    let code = match routine["routineType"].as_str() {
                        Some("PROCEDURE") => "P",
                        Some("TABLE_VALUED_FUNCTION") => "TF",
                        _ => "FN",
                    };
                    vec![
                        text(dataset.as_str()),
                        optional(routine["routineReference"]["routineId"].as_str()),
                        text(code),
                        date(&routine["creationTime"]),
                        date(&routine["lastModifiedTime"]),
                    ]
                })
                .collect(),
            CatalogRequest::Models { dataset } => self
                .models(dataset.as_deref())
                .await?
                .iter()
                .map(|(dataset, model)| {
                    vec![
                        text(dataset.as_str()),
                        optional(model["modelReference"]["modelId"].as_str()),
                        optional(model["modelType"].as_str()),
                        date(&model["creationTime"]),
                        date(&model["lastModifiedTime"]),
                    ]
                })
                .collect(),
            CatalogRequest::Inventory { dataset } => self.inventory(dataset.as_deref()).await?,
            CatalogRequest::Comments {
                dataset,
                table,
                search,
            } => {
                self.comments(dataset.as_deref(), table.as_deref(), search.as_deref())
                    .await?
            }
            CatalogRequest::Columns { dataset, table } => {
                let details = self.table(dataset, table, false).await?;
                columns_of(&details)?
                    .iter()
                    .map(|column| {
                        vec![
                            text(column.name.as_str()),
                            text(column.type_name()),
                            CellValue::Null,
                            CellValue::Null,
                            CellValue::Null,
                            CellValue::Bool(column.is_nullable()),
                            CellValue::Bool(false),
                            CellValue::Bool(false),
                        ]
                    })
                    .collect()
            }
            CatalogRequest::AllColumns => {
                let mut rows = Vec::new();
                for (entry, details) in self.bulk().await? {
                    for column in columns_of(&details)? {
                        rows.push(vec![
                            text(entry.dataset.as_str()),
                            text(entry.name.as_str()),
                            text(column.name.as_str()),
                            text(column.type_name()),
                            CellValue::Bool(column.is_nullable()),
                            CellValue::Bool(false),
                        ]);
                    }
                }
                rows
            }
            CatalogRequest::AllPrimaryKeys => {
                let mut rows = Vec::new();
                for (entry, details) in self.bulk().await? {
                    for (i, column) in primary_key(&details).into_iter().enumerate() {
                        rows.push(vec![
                            text(entry.dataset.as_str()),
                            text(entry.name.as_str()),
                            text(column),
                            CellValue::I64(i as i64 + 1),
                        ]);
                    }
                }
                rows
            }
            CatalogRequest::AllForeignKeys => {
                let mut rows = Vec::new();
                for (entry, details) in self.bulk().await? {
                    for key in foreign_keys(&details) {
                        for (from, to) in &key.columns {
                            rows.push(vec![
                                text(key.name.as_str()),
                                text(entry.dataset.as_str()),
                                text(entry.name.as_str()),
                                text(from.as_str()),
                                text(key.dataset.as_str()),
                                text(key.table.as_str()),
                                text(to.as_str()),
                            ]);
                        }
                    }
                }
                rows
            }
            CatalogRequest::RoutineParameters { dataset, routine } => {
                let request = request::get_routine(self.project(), dataset, routine);
                parameters(&self.client.read(&request).await?)
            }
            CatalogRequest::DependentViews { dataset, table } => {
                self.dependent_views(dataset, table).await?
            }
            CatalogRequest::Constraints { dataset, table } => {
                let details = self.table(dataset, table, false).await?;
                let mut rows = Vec::new();
                if !primary_key(&details).is_empty() {
                    rows.push(vec![text("PRIMARY KEY"), text("PRIMARY_KEY_CONSTRAINT")]);
                }
                for key in foreign_keys(&details) {
                    rows.push(vec![text(key.name), text("FOREIGN_KEY_CONSTRAINT")]);
                }
                rows
            }
            CatalogRequest::ConstraintDefinition {
                dataset,
                table,
                name,
            } => {
                let details = self.table(dataset, table, false).await?;
                let key = primary_key(&details);
                let found = if name == "PRIMARY KEY" && !key.is_empty() {
                    Some(primary_key_clause(&key))
                } else {
                    foreign_keys(&details)
                        .iter()
                        .find(|key| key.name == *name)
                        .map(ForeignKey::clause)
                };
                found.map(|clause| vec![text(clause)]).into_iter().collect()
            }
            CatalogRequest::ExternalTableDefinition { dataset, table } => {
                let details = self.table(dataset, table, false).await?;
                let external = &details["externalDataConfiguration"];
                let uris = strings(&external["sourceUris"]).join(", ");
                let mut row = vec![
                    optional(Some(uris.as_str())),
                    optional(external["connectionId"].as_str()),
                    optional(external["sourceFormat"].as_str()),
                ];
                row.resize(request.columns().len(), CellValue::Null);
                vec![row]
            }
            CatalogRequest::TableGeneral { dataset, table } => {
                let details = self.table(dataset, table, true).await?;
                let columns = columns_of(&details)?;
                let kind = details["type"].as_str().unwrap_or("TABLE");
                let partitioning = partition_by(&details, &columns);
                let clustering = strings(&details["clustering"]["fields"]).join(", ");
                let require_partition_filter = details["requirePartitionFilter"].as_bool()
                    == Some(true)
                    || details["timePartitioning"]["requirePartitionFilter"].as_bool()
                        == Some(true);
                vec![vec![
                    text(dataset.as_str()),
                    text(table.as_str()),
                    date(&details["creationTime"]),
                    date(&details["lastModifiedTime"]),
                    number(int(&details["numRows"])),
                    text(kind),
                    optional(details["location"].as_str()),
                    optional(partitioning.as_deref()),
                    optional((!clustering.is_empty()).then_some(clustering.as_str())),
                    CellValue::Bool(require_partition_filter),
                    number(int(&details["numBytes"])),
                    number(int(&details["numActiveLogicalBytes"])),
                    number(int(&details["numLongTermLogicalBytes"])),
                    number(int(&details["numActivePhysicalBytes"])),
                    number(int(&details["numLongTermPhysicalBytes"])),
                ]]
            }
            CatalogRequest::ProjectGeneral { project } => {
                let mut row = vec![text(project.as_str()), text("ONLINE")];
                row.resize(request.columns().len(), CellValue::Null);
                vec![row]
            }
            CatalogRequest::ColumnGeneral {
                dataset,
                table,
                column,
            } => {
                let details = self.table(dataset, table, false).await?;
                let columns = columns_of(&details)?;
                columns
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| c.name.eq_ignore_ascii_case(column))
                    .map(|(i, c)| {
                        vec![
                            text(dataset.as_str()),
                            text(table.as_str()),
                            text(c.name.as_str()),
                            CellValue::I64(i as i64 + 1),
                            text(c.type_name()),
                            CellValue::Null,
                            CellValue::Null,
                            CellValue::Null,
                            CellValue::Bool(c.is_nullable()),
                            optional(c.default_value_expression.as_deref()),
                            CellValue::Bool(false),
                            CellValue::Bool(false),
                            optional(c.collation.as_deref()),
                        ]
                    })
                    .collect()
            }
            CatalogRequest::ObjectGeneral { dataset, object } => {
                let (kind, details) = self.object(dataset, object).await?;
                vec![vec![
                    text(dataset.as_str()),
                    text(object.as_str()),
                    text(kind),
                    date(&details["creationTime"]),
                    date(&details["lastModifiedTime"]),
                ]]
            }
            CatalogRequest::ColumnDefaults { dataset, table } => {
                let details = self.table(dataset, table, false).await?;
                columns_of(&details)?
                    .iter()
                    .filter_map(|column| {
                        let expression = column.default_value_expression.as_deref()?;
                        Some(vec![
                            text(column.name.as_str()),
                            text(expression),
                            CellValue::Null,
                        ])
                    })
                    .collect()
            }
            CatalogRequest::Definition { dataset, object } => {
                let (kind, details) = self.object(dataset, object).await?;
                let concrete = if kind == "ROUTINE" {
                    object.as_str()
                } else {
                    details["tableReference"]["tableId"]
                        .as_str()
                        .filter(|id| !id.is_empty())
                        .unwrap_or(object.as_str())
                };
                let name = quoted_name(self.project(), dataset, concrete);
                let ddl = if kind == "ROUTINE" {
                    routine_ddl(&name, &details)
                } else {
                    table_ddl(&name, &details, &columns_of(&details)?)
                };
                vec![vec![text(ddl)]]
            }
        })
    }

    async fn listed(
        &mut self,
        dataset: Option<&str>,
        wanted: fn(&TableEntry) -> bool,
    ) -> StudioResult<Vec<Row>> {
        Ok(self
            .tables(dataset)
            .await?
            .into_iter()
            .filter(wanted)
            .map(|t| {
                let created = date(&t.created);
                vec![text(t.dataset), text(t.name), created, CellValue::Null]
            })
            .collect())
    }

    async fn inventory(&mut self, dataset: Option<&str>) -> StudioResult<Vec<Row>> {
        let mut rows = Vec::new();
        for table in self.tables(dataset).await? {
            let kind = if table.is_view() {
                "VIEW"
            } else if table.is_materialized_view() {
                "MATERIALIZED VIEW"
            } else if table.is_external() {
                "EXTERNAL TABLE"
            } else if table.is_snapshot() {
                "SNAPSHOT"
            } else if table.is_clone() {
                "CLONE"
            } else {
                "TABLE"
            };
            let created = date(&table.created);
            rows.push(vec![
                text(kind),
                text(table.dataset),
                text(table.name),
                CellValue::Null,
                CellValue::Null,
                created,
                CellValue::Null,
                CellValue::Null,
            ]);
        }
        for (dataset, routine) in self.routines(dataset).await? {
            let kind = match routine["routineType"].as_str() {
                Some("PROCEDURE") => "PROCEDURE",
                _ => "FUNCTION",
            };
            rows.push(vec![
                text(kind),
                text(dataset),
                optional(routine["routineReference"]["routineId"].as_str()),
                CellValue::Null,
                CellValue::Null,
                date(&routine["creationTime"]),
                date(&routine["lastModifiedTime"]),
                optional(routine["description"].as_str()),
            ]);
        }
        Ok(rows)
    }

    async fn comments(
        &mut self,
        dataset: Option<&str>,
        table: Option<&str>,
        search: Option<&str>,
    ) -> StudioResult<Vec<Row>> {
        let tables = match (dataset, table) {
            (Some(dataset), Some(table)) => {
                let details = self.table(dataset, table, false).await?;
                vec![(dataset.to_string(), table.to_string(), details)]
            }
            _ => self
                .bulk()
                .await?
                .into_iter()
                .filter(|(entry, _)| dataset.is_none_or(|d| d == entry.dataset))
                .map(|(entry, details)| (entry.dataset, entry.name, details))
                .collect(),
        };
        let wanted = search.map(str::to_lowercase);
        let matches = |comment: &str| {
            wanted
                .as_ref()
                .is_none_or(|wanted| comment.to_lowercase().contains(wanted.as_str()))
        };
        let mut rows = Vec::new();
        for (dataset, name, details) in &tables {
            let mut push = |column: Option<&str>, comment: Option<&str>| {
                if let Some(comment) = comment.filter(|c| !c.is_empty() && matches(c)) {
                    rows.push(vec![
                        text(dataset.as_str()),
                        text(name.as_str()),
                        optional(column),
                        text(comment),
                    ]);
                }
            };
            push(None, details["description"].as_str());
            for column in columns_of(details)? {
                push(Some(column.name.as_str()), column.description.as_deref());
            }
        }
        Ok(rows)
    }

    /// Views in the same dataset whose text names the table. Other datasets
    /// are not searched: that would read every view of the project.
    async fn dependent_views(&mut self, dataset: &str, table: &str) -> StudioResult<Vec<Row>> {
        let views: Vec<TableEntry> = self
            .tables(Some(dataset))
            .await?
            .into_iter()
            .filter(|t| t.is_view() || t.is_materialized_view())
            .collect();
        let mut rows = Vec::new();
        for view in views {
            let request = request::get_table(self.project(), dataset, &view.detail, false);
            let details = read_cached(self.client, &request).await?;
            let definition = view_text(&details);
            if names_table(definition, table.trim_end_matches('*')) {
                rows.push(vec![
                    text(view.dataset.as_str()),
                    text(view.name.as_str()),
                    CellValue::Bool(view.is_materialized_view()),
                    text(definition),
                ]);
            }
        }
        self.notes
            .push(format!("Only views in dataset {dataset} were searched."));
        Ok(rows)
    }

    /// A table or view, or else a routine, with its kind.
    async fn object(&mut self, dataset: &str, object: &str) -> StudioResult<(String, Value)> {
        match self.table(dataset, object, false).await {
            Ok(details) => {
                let kind = details["type"].as_str().unwrap_or("TABLE").to_string();
                Ok((kind, details))
            }
            Err(error) if stops_everything(&error) => Err(error),
            Err(error) => {
                let request = request::get_routine(self.project(), dataset, object);
                match self.client.read(&request).await {
                    Ok(details) => Ok(("ROUTINE".to_string(), details)),
                    Err(_) => Err(error),
                }
            }
        }
    }
}

pub(super) async fn answer(
    client: &BigQueryClient,
    request: &CatalogRequest,
) -> StudioResult<Answer> {
    let mut catalog = Catalog {
        client,
        notes: Vec::new(),
    };
    if catalog.project().is_empty()
        && !matches!(
            request,
            CatalogRequest::Projects
                | CatalogRequest::ServerCapability
                | CatalogRequest::Empty { .. }
        )
    {
        return Err(StudioError::InvalidProfile(
            "choose a BigQuery project first".to_string(),
        ));
    }
    let rows = catalog.rows(request).await?;
    Ok(Answer {
        set: MaterializedResultSet {
            columns: request
                .columns()
                .into_iter()
                .map(|name| ResultColumn {
                    name,
                    data_type: "STRING".to_string(),
                    nullable: true,
                })
                .collect(),
            rows,
        },
        notes: catalog.notes,
    })
}

/// Errors that every further call would meet as well.
fn stops_everything(error: &StudioError) -> bool {
    matches!(
        error,
        StudioError::QueryCancelled
            | StudioError::Authentication(_)
            | StudioError::AuthenticationMessage(_)
            | StudioError::Connection(_)
            | StudioError::ConnectionMessage(_)
    )
}

type Cache = parking_lot::Mutex<HashMap<[u8; 32], (String, Instant, Value)>>;

fn cache() -> &'static Cache {
    static CACHE: OnceLock<Cache> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// Forget table details for this connection after a statement that may have
/// changed them, without evicting cached metadata for other connections.
pub(super) fn forget_cached(client: &BigQueryClient) {
    let ns = client.cache_namespace();
    cache().lock().retain(|_, (entry_ns, _, _)| entry_ns != &ns);
}

/// Resolve a `prefix_*` date-sharded table name to its newest concrete shard
/// name in `project.dataset`; non-wildcard names are returned unchanged.
pub(super) async fn resolve_detail_name(
    client: &BigQueryClient,
    project: &str,
    dataset: &str,
    table: &str,
) -> StudioResult<String> {
    if !table.ends_with("_*") {
        return Ok(table.to_string());
    }
    let listed = list_all(client, &request::list_tables(project, dataset), "tables").await?;
    let entries = table_entries(dataset, &listed.items);
    Ok(entries
        .into_iter()
        .find(|entry| entry.name == table)
        .map_or_else(|| table.to_string(), |entry| entry.detail))
}

/// The key holds the stable account/project scope, path, and query parameters:
/// different accounts never share answers, query params like `view=` never
/// collide, and hourly bearer token refreshes do not bust the cache.
async fn read_cached(client: &BigQueryClient, request: &ApiRequest) -> StudioResult<Value> {
    let key: [u8; 32] = Sha256::digest(client.cache_scope(request)).into();
    let cached = cache()
        .lock()
        .get(&key)
        .filter(|(_, at, _)| at.elapsed() < CACHE_TTL)
        .map(|(_, _, value)| value.clone());
    if let Some(value) = cached {
        return Ok(value);
    }
    let value = client.read(request).await?;
    let mut cache = cache().lock();
    if cache.len() >= MAX_CACHED_TABLES {
        cache.clear();
    }
    cache.insert(
        key,
        (client.cache_namespace(), Instant::now(), value.clone()),
    );
    Ok(value)
}

fn columns_of(table: &Value) -> StudioResult<Vec<Field>> {
    schema_fields(&table["schema"]).map_err(super::decode_error)
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

fn primary_key(table: &Value) -> Vec<String> {
    strings(&table["tableConstraints"]["primaryKey"]["columns"])
}

struct ForeignKey {
    name: String,
    project: String,
    dataset: String,
    table: String,
    /// (column here, column there)
    columns: Vec<(String, String)>,
}

impl ForeignKey {
    fn clause(&self) -> String {
        let side = |pick: fn(&(String, String)) -> &String| {
            self.columns
                .iter()
                .map(|pair| quoted(pick(pair)))
                .collect::<Vec<_>>()
                .join(", ")
        };
        format!(
            "CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({}) NOT ENFORCED",
            quoted(&self.name),
            side(|pair| &pair.0),
            quoted_name(&self.project, &self.dataset, &self.table),
            side(|pair| &pair.1)
        )
    }
}

fn foreign_keys(table: &Value) -> Vec<ForeignKey> {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
    table["tableConstraints"]["foreignKeys"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(i, key)| {
            let name = text(&key["name"]);
            ForeignKey {
                name: if name.is_empty() {
                    format!("fk_{}", i + 1)
                } else {
                    name
                },
                project: text(&key["referencedTable"]["projectId"]),
                dataset: text(&key["referencedTable"]["datasetId"]),
                table: text(&key["referencedTable"]["tableId"]),
                columns: key["columnReferences"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|pair| {
                        (
                            text(&pair["referencingColumn"]),
                            text(&pair["referencedColumn"]),
                        )
                    })
                    .collect(),
            }
        })
        .collect()
}

/// A `StandardSqlDataType` as text.
fn routine_type(kind: &Value) -> String {
    match kind["typeKind"].as_str() {
        Some("ARRAY") => format!("ARRAY<{}>", routine_type(&kind["arrayElementType"])),
        Some("RANGE") => format!("RANGE<{}>", routine_type(&kind["rangeElementType"])),
        Some("STRUCT") => {
            let fields: Vec<String> = kind["structType"]["fields"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|field| {
                    let name = field["name"].as_str().unwrap_or_default();
                    format!("{name} {}", routine_type(&field["type"]))
                        .trim()
                        .to_string()
                })
                .collect();
            format!("STRUCT<{}>", fields.join(", "))
        }
        Some(name) => name.to_string(),
        None => "ANY TYPE".to_string(),
    }
}

fn arguments(routine: &Value) -> impl Iterator<Item = &Value> {
    routine["arguments"].as_array().into_iter().flatten()
}

fn parameters(routine: &Value) -> Vec<Row> {
    arguments(routine)
        .map(|argument| {
            vec![
                optional(argument["name"].as_str()),
                text(routine_type(&argument["dataType"])),
                CellValue::Null,
                CellValue::Null,
                CellValue::Null,
                CellValue::Bool(matches!(argument["mode"].as_str(), Some("OUT" | "INOUT"))),
                CellValue::Bool(false),
            ]
        })
        .collect()
}

fn view_text(table: &Value) -> &str {
    table["view"]["query"]
        .as_str()
        .or_else(|| table["materializedView"]["query"].as_str())
        .unwrap_or_default()
}

/// Whether `sql` contains `table` as a whole name.
fn names_table(sql: &str, table: &str) -> bool {
    let is_name = |c: char| c.is_alphanumeric() || c == '_';
    !table.is_empty()
        && sql.match_indices(table).any(|(at, _)| {
            let before = sql[..at].chars().next_back();
            let after = sql[at + table.len()..].chars().next();
            !before.is_some_and(is_name) && (table.ends_with('_') || !after.is_some_and(is_name))
        })
}

fn quoted(name: &str) -> String {
    format!("`{}`", name.replace('\\', "\\\\").replace('`', "\\`"))
}

fn quoted_name(project: &str, dataset: &str, name: &str) -> String {
    quoted(&format!("{project}.{dataset}.{name}"))
}

fn base_table_name(reference: &Value) -> Option<String> {
    let project = reference["projectId"].as_str().filter(|s| !s.is_empty())?;
    let dataset = reference["datasetId"].as_str().filter(|s| !s.is_empty())?;
    let table = reference["tableId"].as_str().filter(|s| !s.is_empty())?;
    Some(quoted_name(project, dataset, table))
}

fn string_literal(value: &str) -> String {
    let mut out = String::from("\"");
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

fn primary_key_clause(columns: &[String]) -> String {
    let columns: Vec<String> = columns.iter().map(|c| quoted(c)).collect();
    format!("PRIMARY KEY ({}) NOT ENFORCED", columns.join(", "))
}

const REBUILT: &str =
    "-- Rebuilt by SQLLY from the object's metadata. Options SQLLY does not know are missing.";

fn options_clause(options: &[String]) -> String {
    if options.is_empty() {
        String::new()
    } else {
        format!("\nOPTIONS (\n  {}\n)", options.join(",\n  "))
    }
}

fn common_options(details: &Value) -> Vec<String> {
    let mut options = Vec::new();
    if let Some(name) = details["friendlyName"].as_str().filter(|s| !s.is_empty()) {
        options.push(format!("friendly_name = {}", string_literal(name)));
    }
    if let Some(about) = details["description"].as_str().filter(|s| !s.is_empty()) {
        options.push(format!("description = {}", string_literal(about)));
    }
    if let Some(labels) = details["labels"].as_object().filter(|l| !l.is_empty()) {
        let pairs: Vec<String> = labels
            .iter()
            .map(|(key, value)| {
                format!(
                    "({}, {})",
                    string_literal(key),
                    string_literal(value.as_str().unwrap_or_default())
                )
            })
            .collect();
        options.push(format!("labels = [{}]", pairs.join(", ")));
    }
    options
}

fn table_ddl(name: &str, details: &Value, columns: &[Field]) -> String {
    let mut options = common_options(details);
    let kind = details["type"].as_str().unwrap_or("TABLE");
    if matches!(kind, "VIEW" | "MATERIALIZED_VIEW") {
        let word = if kind == "VIEW" {
            "VIEW"
        } else {
            "MATERIALIZED VIEW"
        };
        return format!(
            "{REBUILT}\nCREATE {word} {name}{}\nAS\n{};\n",
            options_clause(&options),
            view_text(details).trim().trim_end_matches(';')
        );
    }
    let mut lines: Vec<String> = columns
        .iter()
        .map(|c| format!("  {}", column_ddl(c)))
        .collect();
    let key = primary_key(details);
    if !key.is_empty() {
        lines.push(format!("  {}", primary_key_clause(&key)));
    }
    lines.extend(
        foreign_keys(details)
            .iter()
            .map(|key| format!("  {}", key.clause())),
    );
    let body = if lines.is_empty() {
        String::new()
    } else {
        format!(" (\n{}\n)", lines.join(",\n"))
    };
    if kind == "EXTERNAL" {
        let external = &details["externalDataConfiguration"];
        if let Some(format) = external["sourceFormat"].as_str() {
            options.push(format!("format = {}", string_literal(format)));
        }
        let uris: Vec<String> = strings(&external["sourceUris"])
            .iter()
            .map(|uri| string_literal(uri))
            .collect();
        if !uris.is_empty() {
            options.push(format!("uris = [{}]", uris.join(", ")));
        }
        let connection = external["connectionId"]
            .as_str()
            .map_or_else(String::new, |id| {
                format!("\nWITH CONNECTION {}", quoted(id))
            });
        return format!(
            "{REBUILT}\nCREATE EXTERNAL TABLE {name}{body}{connection}{};\n",
            options_clause(&options)
        );
    }
    if kind == "SNAPSHOT"
        && let Some(base) = base_table_name(&details["snapshotDefinition"]["baseTableReference"])
    {
        let as_of = details["snapshotDefinition"]["snapshotTime"]
            .as_str()
            .filter(|t| !t.is_empty())
            .map_or_else(String::new, |t| {
                format!("\nFOR SYSTEM_TIME AS OF TIMESTAMP {}", string_literal(t))
            });
        return format!(
            "{REBUILT}\nCREATE SNAPSHOT TABLE {name}\nCLONE {base}{as_of}{};\n",
            options_clause(&options)
        );
    }
    if kind == "CLONE"
        && let Some(base) = base_table_name(&details["cloneDefinition"]["baseTableReference"])
    {
        let as_of = details["cloneDefinition"]["cloneTime"]
            .as_str()
            .filter(|t| !t.is_empty())
            .map_or_else(String::new, |t| {
                format!("\nFOR SYSTEM_TIME AS OF TIMESTAMP {}", string_literal(t))
            });
        return format!(
            "{REBUILT}\nCREATE TABLE {name}\nCLONE {base}{as_of}{};\n",
            options_clause(&options)
        );
    }
    if details["requirePartitionFilter"].as_bool() == Some(true)
        || details["timePartitioning"]["requirePartitionFilter"].as_bool() == Some(true)
    {
        options.push("require_partition_filter = TRUE".to_string());
    }
    if let Some(ms) = int(&details["timePartitioning"]["expirationMs"]) {
        options.push(format!(
            "partition_expiration_days = {}",
            ms as f64 / 86_400_000.0
        ));
    }
    let partition = partition_by(details, columns)
        .map_or_else(String::new, |by| format!("\nPARTITION BY {by}"));
    let clustered: Vec<String> = strings(&details["clustering"]["fields"])
        .iter()
        .map(|c| quoted(c))
        .collect();
    let cluster = if clustered.is_empty() {
        String::new()
    } else {
        format!("\nCLUSTER BY {}", clustered.join(", "))
    };
    let note = match kind {
        "TABLE" => String::new(),
        other => format!(
            "\n-- BigQuery lists this object as {other}; this shows its columns as a table."
        ),
    };
    format!(
        "{REBUILT}{note}\nCREATE TABLE {name}{body}{partition}{cluster}{};\n",
        options_clause(&options)
    )
}

fn column_ddl(column: &Field) -> String {
    let mut out = format!("{} {}", quoted(&column.name), column.type_name());
    if let Some(collation) = column.collation.as_deref().filter(|c| !c.is_empty()) {
        out.push_str(&format!(" COLLATE {}", string_literal(collation)));
    }
    if let Some(default) = &column.default_value_expression {
        out.push_str(&format!(" DEFAULT {default}"));
    }
    if !column.is_nullable() {
        out.push_str(" NOT NULL");
    }
    if let Some(about) = column.description.as_deref().filter(|d| !d.is_empty()) {
        out.push_str(&format!(
            " OPTIONS (description = {})",
            string_literal(about)
        ));
    }
    out
}

fn partition_by(details: &Value, columns: &[Field]) -> Option<String> {
    let range = &details["rangePartitioning"];
    if let Some(field) = range["field"].as_str() {
        let bound = |name: &str| int_text(&range["range"][name]);
        return Some(format!(
            "RANGE_BUCKET({}, GENERATE_ARRAY({}, {}, {}))",
            quoted(field),
            bound("start"),
            bound("end"),
            bound("interval")
        ));
    }
    let time = &details["timePartitioning"];
    let unit = time["type"].as_str()?;
    let Some(field) = time["field"].as_str() else {
        return Some(if unit == "DAY" {
            "_PARTITIONDATE".to_string()
        } else {
            format!("TIMESTAMP_TRUNC(_PARTITIONTIME, {unit})")
        });
    };
    let kind = columns
        .iter()
        .find(|c| c.name.eq_ignore_ascii_case(field))
        .map(Field::type_name);
    Some(match (kind.as_deref(), unit) {
        (Some("DATE"), "DAY") => quoted(field),
        (Some("DATE"), _) => format!("DATE_TRUNC({}, {unit})", quoted(field)),
        (Some("DATETIME"), _) => format!("DATETIME_TRUNC({}, {unit})", quoted(field)),
        _ => format!("TIMESTAMP_TRUNC({}, {unit})", quoted(field)),
    })
}

/// A signed int64 sent as a string, kept as text: range bounds may be
/// negative.
fn int_text(value: &Value) -> String {
    match value {
        Value::String(text) if text.parse::<i64>().is_ok() => text.clone(),
        Value::Number(number) => number.to_string(),
        _ => "NULL".to_string(),
    }
}

fn routine_ddl(name: &str, routine: &Value) -> String {
    let procedure = routine["routineType"].as_str() == Some("PROCEDURE");
    let word = match routine["routineType"].as_str() {
        Some("PROCEDURE") => "PROCEDURE",
        Some("TABLE_VALUED_FUNCTION") => "TABLE FUNCTION",
        Some("AGGREGATE_FUNCTION") => "AGGREGATE FUNCTION",
        _ => "FUNCTION",
    };
    let parameters: Vec<String> = arguments(routine)
        .map(|argument| {
            let mode = argument["mode"]
                .as_str()
                .filter(|mode| procedure && matches!(*mode, "IN" | "OUT" | "INOUT"))
                .map_or_else(String::new, |mode| format!("{mode} "));
            format!(
                "{mode}{} {}",
                quoted(argument["name"].as_str().unwrap_or_default()),
                routine_type(&argument["dataType"])
            )
        })
        .collect();
    let returns = if routine["returnType"].is_object() {
        format!("\nRETURNS {}", routine_type(&routine["returnType"]))
    } else {
        String::new()
    };
    let language = routine["language"].as_str().unwrap_or("SQL");
    let code = routine["definitionBody"]
        .as_str()
        .unwrap_or_default()
        .trim();
    let options = options_clause(&common_options(routine));
    let head = format!("{REBUILT}\nCREATE {word} {name}({})", parameters.join(", "));
    if !routine["remoteFunctionOptions"].is_null() {
        let remote = &routine["remoteFunctionOptions"];
        return format!(
            "{head}{returns}\nREMOTE WITH CONNECTION {}\nOPTIONS (endpoint = {});\n",
            quoted(remote["connection"].as_str().unwrap_or_default()),
            string_literal(remote["endpoint"].as_str().unwrap_or_default())
        );
    }
    match (language, procedure) {
        ("SQL", true) => format!("{head}{options}\n{code};\n"),
        ("SQL", false) if word == "TABLE FUNCTION" => {
            format!("{head}{returns}{options}\nAS\n{code};\n")
        }
        ("SQL", false) => format!("{head}{returns}{options}\nAS (\n{code}\n);\n"),
        _ => {
            let language = if language == "JAVASCRIPT" {
                "js"
            } else {
                language
            };
            format!(
                "{head}{returns}\nLANGUAGE {language}{options}\nAS {};\n",
                string_literal(code)
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn listed(name: &str, kind: &str) -> Value {
        json!({ "tableReference": { "tableId": name }, "type": kind })
    }

    #[test]
    fn date_shards_are_shown_once() {
        let items = [
            listed("events_20240102", "TABLE"),
            listed("events_20240103", "TABLE"),
            listed("events_20240101", "TABLE"),
            listed("lonely_20240101", "TABLE"),
            listed("serial_12345678", "TABLE"),
            listed("serial_99999999", "TABLE"),
            listed("v_20240101", "VIEW"),
            listed("v_20240102", "VIEW"),
        ];
        let entries = table_entries("d", &items);
        let names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "events_*",
                "lonely_20240101",
                "serial_12345678",
                "serial_99999999",
                "v_20240101",
                "v_20240102"
            ]
        );
        assert_eq!(entries[0].detail, "events_20240103");
    }

    #[test]
    fn shard_names_are_read_by_character_not_byte() {
        assert_eq!(shard_prefix("ééééé"), None);
        assert_eq!(shard_prefix("_20240101"), None);
        assert_eq!(shard_prefix("a_20240230"), None);
        assert_eq!(shard_prefix("a_20240229"), Some("a_"));
    }

    #[test]
    fn a_table_is_rebuilt_with_its_layout_and_keys() {
        let details = json!({
            "type": "TABLE",
            "description": "Orders \"2024\"",
            "schema": { "fields": [
                { "name": "id", "type": "INTEGER", "mode": "REQUIRED" },
                { "name": "day", "type": "DATE" },
                { "name": "total", "type": "NUMERIC", "precision": "10", "scale": "2",
                  "defaultValueExpression": "0" },
                { "name": "lines", "type": "RECORD", "mode": "REPEATED",
                  "fields": [{ "name": "sku", "type": "STRING" }] }
            ] },
            "timePartitioning": { "type": "MONTH", "field": "day" },
            "clustering": { "fields": ["id"] },
            "tableConstraints": {
                "primaryKey": { "columns": ["id"] },
                "foreignKeys": [{
                    "name": "fk",
                    "referencedTable": { "projectId": "p", "datasetId": "d", "tableId": "u" },
                    "columnReferences": [
                        { "referencingColumn": "id", "referencedColumn": "uid" }
                    ]
                }]
            }
        });
        let ddl = table_ddl("`p.d.t`", &details, &columns_of(&details).unwrap());
        assert_eq!(
            ddl,
            format!(
                "{REBUILT}\nCREATE TABLE `p.d.t` (\n  `id` INT64 NOT NULL,\n  `day` DATE,\n  `total` NUMERIC(10, 2) DEFAULT 0,\n  `lines` ARRAY<STRUCT<sku STRING>>,\n  PRIMARY KEY (`id`) NOT ENFORCED,\n  CONSTRAINT `fk` FOREIGN KEY (`id`) REFERENCES `p.d.u` (`uid`) NOT ENFORCED\n)\nPARTITION BY DATE_TRUNC(`day`, MONTH)\nCLUSTER BY `id`\nOPTIONS (\n  description = \"Orders \\\"2024\\\"\"\n);\n"
            )
        );
    }

    #[test]
    fn views_and_routines_are_rebuilt() {
        let view = json!({ "type": "VIEW", "view": { "query": "SELECT 1 AS a;" } });
        assert_eq!(
            table_ddl("`p.d.v`", &view, &[]),
            format!("{REBUILT}\nCREATE VIEW `p.d.v`\nAS\nSELECT 1 AS a;\n")
        );
        let function = json!({
            "routineType": "SCALAR_FUNCTION", "language": "SQL", "definitionBody": "x + 1",
            "arguments": [{ "name": "x", "dataType": { "typeKind": "INT64" } }],
            "returnType": { "typeKind": "INT64" }
        });
        assert_eq!(
            routine_ddl("`p.d.f`", &function),
            format!(
                "{REBUILT}\nCREATE FUNCTION `p.d.f`(`x` INT64)\nRETURNS INT64\nAS (\nx + 1\n);\n"
            )
        );
    }

    #[test]
    fn a_table_name_is_matched_whole() {
        assert!(names_table("SELECT * FROM `p.d.orders`", "orders"));
        assert!(!names_table("SELECT * FROM d.orders_old", "orders"));
        assert!(names_table("SELECT * FROM `d.events_2024*`", "events_"));
        assert!(!names_table("SELECT 1", ""));
    }

    #[test]
    fn snapshots_and_clones_rebuild_with_clone_ddl() {
        let snap = json!({
            "type": "SNAPSHOT",
            "snapshotDefinition": {
                "baseTableReference": { "projectId": "p", "datasetId": "d", "tableId": "orders" },
                "snapshotTime": "2026-01-15T00:00:00Z"
            }
        });
        assert_eq!(
            table_ddl("`p.d.orders_snap`", &snap, &[]),
            format!(
                "{REBUILT}\nCREATE SNAPSHOT TABLE `p.d.orders_snap`\nCLONE `p.d.orders`\nFOR SYSTEM_TIME AS OF TIMESTAMP \"2026-01-15T00:00:00Z\";\n"
            )
        );
        let clone = json!({
            "type": "CLONE",
            "cloneDefinition": {
                "baseTableReference": { "projectId": "p", "datasetId": "d", "tableId": "orders" },
                "cloneTime": "2026-01-16T12:00:00Z"
            }
        });
        assert_eq!(
            table_ddl("`p.d.orders_clone`", &clone, &[]),
            format!(
                "{REBUILT}\nCREATE TABLE `p.d.orders_clone`\nCLONE `p.d.orders`\nFOR SYSTEM_TIME AS OF TIMESTAMP \"2026-01-16T12:00:00Z\";\n"
            )
        );
    }
}
