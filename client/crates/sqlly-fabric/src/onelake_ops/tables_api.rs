//! The OneLake table APIs: an item's schemas, tables and columns as Delta
//! (Unity Catalog style) and Iceberg (REST catalog) clients see them. Only
//! metadata is read.
//!
//! - <https://learn.microsoft.com/en-us/fabric/onelake/table-apis/delta-table-apis-get-started>
//! - <https://learn.microsoft.com/en-us/fabric/onelake/table-apis/iceberg-table-apis-get-started>

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;

use super::storage_get;
use crate::model::ResourceKey;
use crate::onelake::OneLakeTransport;
use crate::rest::{ApiError, Listing, encode_path_segment, json_str, non_empty};

pub const ONELAKE_TABLE_HOST: &str = "onelake.table.fabric.microsoft.com";
pub const DOCS_TABLE_APIS: &str =
    "https://learn.microsoft.com/en-us/fabric/onelake/table-apis/delta-table-apis-overview";

const MAX_REPLY_BYTES: u64 = 32 * 1024 * 1024;
const MAX_PAGES: usize = 20;
/// Schemas whose tables one listing reads.
pub const SCHEMA_BUDGET: usize = 50;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TableRef {
    pub schema: String,
    pub name: String,
    pub format: String,
    pub location: String,
}

impl TableRef {
    pub fn display(&self) -> String {
        format!("{}.{}", self.schema, self.name)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TableColumn {
    pub name: String,
    pub data_type: String,
    pub nullable: Option<bool>,
    /// `None` when the service does not say.
    pub is_partition: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DeltaDetails {
    pub format: String,
    pub location: String,
    pub table_id: Option<String>,
    pub created: Option<DateTime<Utc>>,
    pub updated: Option<DateTime<Utc>>,
    pub columns: Vec<TableColumn>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct IcebergSnapshot {
    pub id: String,
    pub at: Option<DateTime<Utc>>,
    pub operation: String,
    pub total_records: Option<u64>,
    pub total_files: Option<u64>,
    pub total_bytes: Option<u64>,
    pub is_current: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct IcebergDetails {
    pub format_version: Option<u64>,
    pub table_id: Option<String>,
    pub location: String,
    pub metadata_location: String,
    pub updated: Option<DateTime<Utc>>,
    pub columns: Vec<TableColumn>,
    /// Newest first.
    pub snapshots: Vec<IcebergSnapshot>,
    /// OneLake made this metadata from a Delta table.
    pub made_from_delta: bool,
}

fn json(body: &[u8]) -> Result<Value, ApiError> {
    serde_json::from_slice(body)
        .map_err(|e| ApiError::InvalidResponse(format!("table API reply is not JSON: {e}")))
}

fn millis(v: &Value, key: &str) -> Option<DateTime<Utc>> {
    DateTime::from_timestamp_millis(v.get(key)?.as_i64()?).filter(|t| t.timestamp() > 0)
}

/// Iceberg sends numbers in a snapshot's summary as strings.
fn number(v: &Value, key: &str) -> Option<u64> {
    let n = v.get(key)?;
    n.as_u64().or_else(|| n.as_str()?.trim().parse().ok())
}

fn list<'v>(v: &'v Value, key: &str) -> Result<&'v [Value], ApiError> {
    match v.get(key) {
        Some(Value::Array(l)) => Ok(l),
        // An empty list may be left out.
        None | Some(Value::Null) if v.is_object() => Ok(&[]),
        _ => Err(ApiError::InvalidResponse(format!(
            "table API reply has no `{key}` list"
        ))),
    }
}

/// `schema.table`, or a table of a lakehouse without schemas, which the table
/// API lists under `dbo`. `None` when a part is empty.
pub fn split_table_name(text: &str) -> Option<(&str, &str)> {
    let (schema, name) = text.split_once('.').unwrap_or(("dbo", text));
    (!schema.is_empty() && !name.is_empty()).then_some((schema, name))
}

pub fn parse_delta_table(body: &[u8]) -> Result<DeltaDetails, ApiError> {
    let v = json(body)?;
    if v.get("name").is_none() && v.get("columns").is_none() {
        return Err(ApiError::InvalidResponse(
            "table API reply describes no table".into(),
        ));
    }
    let mut columns: Vec<(u64, TableColumn)> = list(&v, "columns")?
        .iter()
        .enumerate()
        .map(|(ix, c)| {
            let name = json_str(c, "type_name").unwrap_or_default();
            let data_type = non_empty(json_str(c, "type_text")).unwrap_or_else(|| {
                match (number(c, "type_precision"), number(c, "type_scale")) {
                    (Some(p), Some(s)) if name.eq_ignore_ascii_case("decimal") => {
                        format!("{name}({p},{s})")
                    }
                    _ => name,
                }
            });
            (
                number(c, "position").unwrap_or(ix as u64),
                TableColumn {
                    name: json_str(c, "name").unwrap_or_default(),
                    data_type,
                    nullable: c.get("nullable").and_then(Value::as_bool),
                    // Fabric answers `partition_index: 0` for every column,
                    // whether the table is partitioned or not.
                    is_partition: None,
                },
            )
        })
        .collect();
    columns.sort_by_key(|(position, _)| *position);
    Ok(DeltaDetails {
        format: json_str(&v, "data_source_format").unwrap_or_default(),
        location: json_str(&v, "storage_location").unwrap_or_default(),
        table_id: non_empty(json_str(&v, "table_id")),
        created: millis(&v, "created_at"),
        updated: millis(&v, "updated_at"),
        columns: columns.into_iter().map(|(_, c)| c).collect(),
    })
}

/// A simple type is a string; a struct, list or map is an object.
fn iceberg_type(t: Option<&Value>) -> String {
    match t {
        Some(Value::String(s)) => s.clone(),
        Some(v @ Value::Object(_)) => json_str(v, "type").unwrap_or_default(),
        _ => String::new(),
    }
}

pub fn parse_iceberg_table(body: &[u8]) -> Result<IcebergDetails, ApiError> {
    let v = json(body)?;
    let m = v
        .get("metadata")
        .filter(|m| m.is_object())
        .ok_or_else(|| ApiError::InvalidResponse("Iceberg reply has no `metadata`".into()))?;
    let id_of = |v: &Value, key: &str| v.get(key).and_then(Value::as_i64);
    let schemas = list(m, "schemas")?;
    let current_schema = id_of(m, "current-schema-id");
    let schema = schemas
        .iter()
        .find(|s| current_schema.is_some() && id_of(s, "schema-id") == current_schema)
        .or_else(|| schemas.last())
        .or_else(|| m.get("schema"));
    let spec_id = id_of(m, "default-spec-id");
    let partition_sources: Vec<i64> = list(m, "partition-specs")?
        .iter()
        .find(|s| id_of(s, "spec-id") == spec_id)
        .and_then(|s| s.get("fields"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|f| id_of(f, "source-id"))
        .collect();
    let columns = schema
        .and_then(|s| s.get("fields"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|f| TableColumn {
            name: json_str(f, "name").unwrap_or_default(),
            data_type: iceberg_type(f.get("type")),
            nullable: f.get("required").and_then(Value::as_bool).map(|r| !r),
            is_partition: id_of(f, "id").map(|id| partition_sources.contains(&id)),
        })
        .collect();
    // -1 is how Iceberg writes "no snapshot yet".
    let current = id_of(m, "current-snapshot-id").filter(|id| *id != -1);
    let mut snapshots: Vec<IcebergSnapshot> = list(m, "snapshots")?
        .iter()
        .map(|s| {
            let summary = s.get("summary").cloned().unwrap_or_default();
            let id = id_of(s, "snapshot-id");
            IcebergSnapshot {
                id: id.map(|i| i.to_string()).unwrap_or_default(),
                at: millis(s, "timestamp-ms"),
                operation: json_str(&summary, "operation").unwrap_or_default(),
                total_records: number(&summary, "total-records"),
                total_files: number(&summary, "total-data-files"),
                total_bytes: number(&summary, "total-files-size"),
                is_current: id.is_some() && id == current,
            }
        })
        .collect();
    snapshots.sort_by_key(|s| std::cmp::Reverse(s.at));
    Ok(IcebergDetails {
        format_version: number(m, "format-version"),
        table_id: non_empty(json_str(m, "table-uuid")),
        location: json_str(m, "location").unwrap_or_default(),
        metadata_location: json_str(&v, "metadata-location").unwrap_or_default(),
        updated: millis(m, "last-updated-ms"),
        columns,
        snapshots,
        made_from_delta: m
            .pointer("/properties/XTABLE_METADATA")
            .is_some_and(|p| !p.is_null()),
    })
}

pub struct TableApiClient<'a, T: OneLakeTransport + ?Sized> {
    pub transport: &'a T,
    pub token: &'a str,
    pub item: ResourceKey,
}

impl<'a, T: OneLakeTransport + ?Sized> TableApiClient<'a, T> {
    pub fn new(transport: &'a T, token: &'a str, item: ResourceKey) -> Self {
        Self {
            transport,
            token,
            item,
        }
    }

    async fn get(&self, url: &str) -> Result<Vec<u8>, ApiError> {
        storage_get(
            self.transport,
            self.token,
            ONELAKE_TABLE_HOST,
            url,
            MAX_REPLY_BYTES,
        )
        .await
        .map(|r| r.body)
    }

    fn delta_url(&self, tail: &str) -> String {
        format!(
            "https://{ONELAKE_TABLE_HOST}/delta/{}/{}/api/2.1/unity-catalog/{tail}",
            encode_path_segment(&self.item.workspace_id),
            encode_path_segment(&self.item.item_id)
        )
    }

    async fn delta_list(&self, first: String, key: &str) -> Result<Listing<Value>, ApiError> {
        let mut items: Vec<Value> = Vec::new();
        let mut url = first.clone();
        for _ in 0..MAX_PAGES {
            let v = json(&self.get(&url).await?)?;
            let page = list(&v, key)?;
            // A service that ignores the page token sends the first page
            // again; that is not more tables.
            if !items.is_empty() && !page.is_empty() && page.first() == items.first() {
                break;
            }
            items.extend_from_slice(page);
            match non_empty(json_str(&v, "next_page_token")) {
                Some(token) => {
                    url = format!("{first}&page_token={}", encode_path_segment(&token));
                }
                None => {
                    return Ok(Listing {
                        items,
                        complete: true,
                    });
                }
            }
        }
        Ok(Listing {
            items,
            complete: false,
        })
    }

    pub async fn schemas(&self) -> Result<Listing<String>, ApiError> {
        let url = self.delta_url(&format!(
            "schemas?catalog_name={}",
            encode_path_segment(&self.item.item_id)
        ));
        let found = self.delta_list(url, "schemas").await?;
        Ok(Listing {
            items: found
                .items
                .iter()
                .filter_map(|s| non_empty(json_str(s, "name")))
                .collect(),
            complete: found.complete,
        })
    }

    pub async fn tables(&self, schema: &str) -> Result<Listing<TableRef>, ApiError> {
        let url = self.delta_url(&format!(
            "tables?catalog_name={}&schema_name={}",
            encode_path_segment(&self.item.item_id),
            encode_path_segment(schema)
        ));
        let found = self.delta_list(url, "tables").await?;
        Ok(Listing {
            items: found
                .items
                .iter()
                .filter_map(|t| {
                    Some(TableRef {
                        schema: non_empty(json_str(t, "schema_name"))
                            .unwrap_or_else(|| schema.to_string()),
                        name: non_empty(json_str(t, "name"))?,
                        format: json_str(t, "data_source_format").unwrap_or_default(),
                        location: json_str(t, "storage_location").unwrap_or_default(),
                    })
                })
                .collect(),
            complete: found.complete,
        })
    }

    /// Every schema's tables, up to [`SCHEMA_BUDGET`] schemas. A schema that
    /// cannot be read makes the listing incomplete; when none can, its error
    /// is returned.
    pub async fn all_tables(
        &self,
        mut on_each: impl FnMut(usize, usize),
    ) -> Result<Listing<TableRef>, ApiError> {
        let schemas = self.schemas().await?;
        let total = schemas.items.len().min(SCHEMA_BUDGET);
        let mut complete = schemas.complete && total == schemas.items.len();
        let mut items = Vec::new();
        let mut read = 0;
        let mut first_error = None;
        for (ix, schema) in schemas.items.iter().take(total).enumerate() {
            match self.tables(schema).await {
                Ok(l) => {
                    read += 1;
                    complete &= l.complete;
                    items.extend(l.items);
                }
                Err(e) => {
                    complete = false;
                    let throttled = matches!(e, ApiError::Throttled { .. });
                    first_error.get_or_insert(e);
                    if throttled {
                        break;
                    }
                }
            }
            on_each(ix + 1, total);
        }
        match first_error {
            Some(e) if read == 0 => Err(e),
            _ => Ok(Listing { items, complete }),
        }
    }

    pub async fn delta_table(&self, schema: &str, table: &str) -> Result<DeltaDetails, ApiError> {
        let catalog = &self.item.item_id;
        let full = encode_path_segment(&format!("{catalog}.{schema}.{table}"));
        let mut tail = format!("tables/{full}");
        if schema.contains('.') || table.contains('.') {
            // The full name alone cannot be split again.
            tail.push_str(&format!(
                "?catalog_name={}&schema_name={}",
                encode_path_segment(catalog),
                encode_path_segment(schema)
            ));
        }
        parse_delta_table(&self.get(&self.delta_url(&tail)).await?)
    }

    pub async fn iceberg_table(
        &self,
        schema: &str,
        table: &str,
    ) -> Result<IcebergDetails, ApiError> {
        let base = format!("https://{ONELAKE_TABLE_HOST}/iceberg/v1");
        let config = json(
            &self
                .get(&format!(
                    "{base}/config?warehouse={}/{}",
                    encode_path_segment(&self.item.workspace_id),
                    encode_path_segment(&self.item.item_id)
                ))
                .await?,
        )?;
        let prefix = config
            .pointer("/overrides/prefix")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mut path = String::new();
        for segment in prefix.split('/').filter(|s| !s.is_empty()) {
            if segment == "." || segment == ".." {
                return Err(ApiError::InvalidResponse(
                    "the Iceberg catalog named an invalid path".into(),
                ));
            }
            path.push('/');
            path.push_str(&encode_path_segment(segment));
        }
        let url = format!(
            "{base}{path}/namespaces/{}/tables/{}",
            encode_path_segment(schema),
            encode_path_segment(table)
        );
        parse_iceberg_table(&self.get(&url).await?)
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::{FakeStorage, ok, with_status};
    use super::*;
    use crate::test_support::run;

    fn key() -> ResourceKey {
        ResourceKey {
            workspace_id: "ws".into(),
            item_id: "it".into(),
        }
    }

    #[test]
    fn a_plain_table_name_means_dbo() {
        assert_eq!(split_table_name("sales"), Some(("dbo", "sales")));
        assert_eq!(split_table_name("s.a.b"), Some(("s", "a.b")));
        assert_eq!(split_table_name(".b").or(split_table_name("")), None);
    }

    #[test]
    fn delta_columns_keep_their_order_and_types() {
        let d = parse_delta_table(r#"{"name":"t","data_source_format":"DELTA","storage_location":"https://x","created_at":1759768029062,"updated_at":0,
            "columns":[{"name":"b","type_name":"DECIMAL","type_precision":18,"type_scale":2,"position":1,"nullable":true},
                       {"name":"a","type_name":"LONG","position":0,"nullable":false,"partition_index":0}]}"#.as_bytes()).unwrap();
        assert_eq!(d.columns[0].name, "a");
        assert_eq!(d.columns[0].is_partition, None, "Fabric does not say");
        assert_eq!(d.columns[1].data_type, "DECIMAL(18,2)");
        assert!(d.created.is_some());
        assert_eq!(d.updated, None);
        assert!(parse_delta_table(b"{}").is_err());
    }

    #[test]
    fn iceberg_shows_the_current_schema_and_snapshot() {
        let d = parse_iceberg_table(r#"{"metadata-location":"abfss://m","metadata":{"format-version":2,"table-uuid":"u","location":"l","last-updated-ms":1759768029062,
            "current-schema-id":1,"schemas":[{"schema-id":0,"fields":[]},{"schema-id":1,"fields":[{"id":1,"name":"id","required":true,"type":"long"},{"id":2,"name":"tags","required":false,"type":{"type":"list"}}]}],
            "default-spec-id":0,"partition-specs":[{"spec-id":0,"fields":[{"source-id":1}]}],
            "current-snapshot-id":9007199254740993,"snapshots":[{"snapshot-id":5,"timestamp-ms":1},{"snapshot-id":9007199254740993,"timestamp-ms":1759768029062,"summary":{"operation":"append","total-records":"12"}}],
            "properties":{"XTABLE_METADATA":"{}"}}}"#.as_bytes()).unwrap();
        assert_eq!(d.columns.len(), 2);
        assert_eq!(
            (d.columns[0].nullable, d.columns[0].is_partition),
            (Some(false), Some(true))
        );
        assert_eq!(d.columns[1].data_type, "list");
        assert_eq!(d.snapshots[0].id, "9007199254740993", "not rounded");
        assert!(d.snapshots[0].is_current);
        assert_eq!(d.snapshots[0].total_records, Some(12));
        assert!(d.made_from_delta);
        assert!(parse_iceberg_table(b"{}").is_err());
    }

    #[test]
    fn a_repeated_page_ends_the_listing_as_incomplete() {
        let page = r#"{"schemas":[{"name":"dbo"}],"next_page_token":"n"}"#;
        let t = FakeStorage::new(vec![ok(page), ok(page)]);
        let l = run(TableApiClient::new(&t, "t", key()).schemas()).unwrap();
        assert_eq!((l.items.len(), l.complete), (1, false));
        assert!(t.urls.borrow()[1].ends_with("schemas?catalog_name=it&page_token=n"));
    }

    #[test]
    fn one_unreadable_schema_leaves_the_others_and_says_so() {
        let schemas = r#"{"schemas":[{"name":"a"},{"name":"b"}]}"#;
        let t = FakeStorage::new(vec![
            ok(schemas),
            with_status(403, &[], ""),
            ok(r#"{"tables":[{"name":"x","schema_name":"b"}]}"#),
        ]);
        let l = run(TableApiClient::new(&t, "t", key()).all_tables(|_, _| {})).unwrap();
        assert_eq!((l.items.len(), l.complete), (1, false));
        let t = FakeStorage::new(vec![
            ok(r#"{"schemas":[{"name":"a"}]}"#),
            with_status(403, &[], ""),
        ]);
        assert!(run(TableApiClient::new(&t, "t", key()).all_tables(|_, _| {})).is_err());
    }

    #[test]
    fn dotted_names_and_the_catalog_prefix_are_sent_safely() {
        let t = FakeStorage::new(vec![ok(r#"{"name":"t"}"#)]);
        run(TableApiClient::new(&t, "t", key()).delta_table("dbo", "a.b")).unwrap();
        assert!(t.urls.borrow()[0].ends_with("tables/it.dbo.a.b?catalog_name=it&schema_name=dbo"));
        let t = FakeStorage::new(vec![ok(r#"{"overrides":{"prefix":"../x"}}"#)]);
        assert!(run(TableApiClient::new(&t, "t", key()).iceberg_table("dbo", "a")).is_err());
        let t = FakeStorage::new(vec![
            ok(r#"{"overrides":{"prefix":"ws/it"}}"#),
            ok(r#"{"metadata":{}}"#),
        ]);
        run(TableApiClient::new(&t, "t", key()).iceberg_table("dbo", "a/b")).unwrap();
        assert!(t.urls.borrow()[1].ends_with("/iceberg/v1/ws/it/namespaces/dbo/tables/a%2Fb"));
    }
}
