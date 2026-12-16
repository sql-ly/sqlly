use futures::stream::{self, StreamExt, TryStreamExt};
use sqlly_core::{ConnectionProfile, ObjectKind, StudioError, StudioResult};
use sqlly_engines::lance::{LanceClient, cancel_handle, open_client};
use sqlly_lance::{LanceError, TablePageRequest};

use super::{BulkColumnRow, DatasetVersionNode, MetadataNode};

pub(super) async fn list_schemas(
    profile: &ConnectionProfile,
    database: &str,
) -> StudioResult<Vec<String>> {
    validate_database(database)?;
    open_client(profile).await?;
    Ok(vec!["main".into()])
}

pub(super) async fn list_schemas_with_counts(
    profile: &ConnectionProfile,
    database: &str,
) -> StudioResult<Vec<(String, Option<u64>)>> {
    validate_database(database)?;
    let client = open_client(profile).await?;
    let count = tables(&client).await?.len() as u64;
    Ok(vec![("main".into(), Some(count))])
}

pub(super) async fn list_tables(
    profile: &ConnectionProfile,
    database: &str,
    schema: Option<&str>,
) -> StudioResult<Vec<MetadataNode>> {
    validate_database(database)?;
    validate_schema(schema)?;
    let client = open_client(profile).await?;
    tables(&client).await
}

async fn tables(client: &LanceClient) -> StudioResult<Vec<MetadataNode>> {
    let cancellation = cancel_handle(client);
    let mut tables = Vec::new();
    let mut start_after = None;
    loop {
        let page = client
            .adapter()
            .list_tables(
                TablePageRequest {
                    limit: 100,
                    start_after: start_after.clone(),
                },
                &cancellation,
            )
            .await
            .map_err(map_error)?;
        tables.extend(
            page.tables
                .into_iter()
                .map(|table| MetadataNode::new(table.name, ObjectKind::Table).with_schema("main")),
        );
        start_after = page.next_cursor;
        if start_after.is_none() {
            return Ok(tables);
        }
    }
}

pub(super) async fn list_columns(
    profile: &ConnectionProfile,
    database: &str,
    schema: &str,
    object: &str,
) -> StudioResult<Vec<MetadataNode>> {
    validate_database(database)?;
    validate_schema(Some(schema))?;
    let client = open_client(profile).await?;
    columns(&client, object).await
}

async fn columns(client: &LanceClient, object: &str) -> StudioResult<Vec<MetadataNode>> {
    let cancellation = cancel_handle(client);
    let schema = client
        .adapter()
        .schema(object, None, &cancellation)
        .await
        .map_err(map_error)?;
    Ok(schema
        .arrow_schema
        .fields()
        .iter()
        .map(|field| {
            let mut detail = field.data_type().to_string();
            detail.push_str(if field.is_nullable() {
                ", nullable"
            } else {
                ", not null"
            });
            MetadataNode::new(field.name(), ObjectKind::Column).with_detail(detail)
        })
        .collect())
}

pub(super) async fn list_all_columns(
    profile: &ConnectionProfile,
    database: &str,
) -> StudioResult<Vec<BulkColumnRow>> {
    validate_database(database)?;
    let client = open_client(profile).await?;
    let cancellation = cancel_handle(&client);
    let tables = tables(&client).await?;
    let per_table: Vec<Vec<BulkColumnRow>> = stream::iter(tables)
        .map(|table| {
            let adapter = client.adapter();
            let cancellation = cancellation.clone();
            async move {
                let schema = adapter
                    .schema(&table.name, None, &cancellation)
                    .await
                    .map_err(map_error)?;
                let table_rows = schema
                    .arrow_schema
                    .fields()
                    .iter()
                    .map(|field| BulkColumnRow {
                        schema: "main".into(),
                        object: table.name.clone(),
                        column: field.name().clone(),
                        type_name: Some(field.data_type().to_string()),
                        nullable: Some(field.is_nullable()),
                        is_identity: false,
                    })
                    .collect::<Vec<_>>();
                Ok::<_, StudioError>(table_rows)
            }
        })
        .buffer_unordered(8)
        .try_collect()
        .await?;
    Ok(per_table.into_iter().flatten().collect())
}

pub(super) async fn list_indexes(
    profile: &ConnectionProfile,
    database: &str,
    schema: &str,
    table: &str,
) -> StudioResult<Vec<MetadataNode>> {
    validate_database(database)?;
    validate_schema(Some(schema))?;
    let client = open_client(profile).await?;
    let cancellation = cancel_handle(&client);
    let indexes = client
        .adapter()
        .indexes(table, None, &cancellation)
        .await
        .map_err(map_error)?;
    Ok(indexes
        .indices
        .into_iter()
        .map(|index| MetadataNode::new(index.name, ObjectKind::Index).with_detail(index.index_type))
        .collect())
}

pub(super) async fn list_dataset_versions(
    profile: &ConnectionProfile,
    database: &str,
    schema: &str,
    table: &str,
) -> StudioResult<Vec<DatasetVersionNode>> {
    validate_database(database)?;
    validate_schema(Some(schema))?;
    let client = open_client(profile).await?;
    let cancellation = cancel_handle(&client);
    let versions = client
        .adapter()
        .versions(table, &cancellation)
        .await
        .map_err(map_error)?;
    Ok(versions
        .versions
        .into_iter()
        .map(|version| DatasetVersionNode {
            is_current: version.version == versions.resolved_version,
            version: version.version,
            timestamp: version.timestamp,
            metadata: version.metadata,
            manifest_size: version.manifest_size,
        })
        .collect())
}

fn validate_database(database: &str) -> StudioResult<()> {
    if database != "main" {
        return Err(StudioError::ObjectNotFound(format!(
            "Lance database `{database}`"
        )));
    }
    Ok(())
}

fn validate_schema(schema: Option<&str>) -> StudioResult<()> {
    if let Some(schema) = schema
        && schema != "main"
    {
        return Err(StudioError::ObjectNotFound(format!(
            "Lance schema `{schema}`"
        )));
    }
    Ok(())
}

fn map_error(error: LanceError) -> StudioError {
    match error {
        LanceError::Cancelled => StudioError::QueryCancelled,
        LanceError::UnsupportedOperation { .. } | LanceError::MetadataUnavailable { .. } => {
            StudioError::CapabilityNotSupported(error.to_string())
        }
        other => StudioError::QueryExecution(other.to_string()),
    }
}
