//! Table overview for the object explorer (spec OBJ, adapter contract `describe`).
//!
//! Every figure says how it was obtained. Row counts come from the engine's exact count;
//! size is the compressed bytes of the resolved version's data files as Lance reports them,
//! which excludes other retained versions, indices, and manifests.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use lance::Dataset;
use lance::dataset::statistics::DatasetStatisticsExt;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::LanceAdapter;
use crate::adapter::ResolvedTable;
use crate::error::{LanceError, Result};
use crate::model::{BackendKind, SchemaMetadata};
use crate::stream::cancellable;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RowCount {
    /// The engine's count of live rows (deletions applied).
    Exact(u64),
    Unknown {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataSize {
    /// Compressed bytes of this version's data files.
    CurrentVersionDataFiles(u64),
    Unknown {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ColumnStorageStat {
    pub column: String,
    pub bytes_on_disk: u64,
    pub share_pct: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StorageSummary {
    /// Total physical rows across all fragments before applying deletion files.
    pub physical_rows: u64,
    /// Deleted rows tracked in fragment deletion files (reclaimable by compaction).
    pub deleted_rows: u64,
    /// Total number of data files across all fragments at the resolved version.
    pub data_file_count: u64,
    /// Number of fragments carrying a deletion file.
    pub deletion_file_count: u64,
    /// Per-column compressed bytes on disk, sorted largest-first.
    pub columns: Vec<ColumnStorageStat>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TableOverview {
    pub table: String,
    pub backend: BackendKind,
    pub resolved_version: u64,
    pub rows: RowCount,
    pub data_size: DataSize,
    /// Dataset URI as the engine reports it.
    pub storage_location: String,
    /// Commit time of the resolved version.
    pub last_updated: Option<DateTime<Utc>>,
    /// Lance file format of the data files, e.g. `2.0`. Never upgraded by SQLLY.
    pub format_version: Option<String>,
    /// `None` when the engine does not report it for this version (managed
    /// LanceDB reports fragment statistics for the latest version only).
    pub fragment_count: Option<u64>,
    pub index_count: Option<u64>,
    /// Per-column storage breakdown and fragment deletion metrics when available.
    pub storage_summary: Option<StorageSummary>,
    pub schema: SchemaMetadata,
}

impl TableOverview {
    /// Typed descriptors for all single-vector (Float16, Float32, Float64, Binary/UInt8)
    /// and multi-vector (`List`/`LargeList` of fixed-size float vectors) columns in the table.
    pub fn vector_columns(&self) -> Vec<crate::model::VectorColumnDescriptor> {
        self.schema.vector_column_descriptors()
    }
}

impl LanceAdapter {
    /// Describes one table at `version` (head when `None`) without scanning row data.
    pub async fn describe_table(
        &self,
        table: &str,
        version: Option<u64>,
        cancellation: &CancellationToken,
    ) -> Result<TableOverview> {
        if self.is_managed() {
            return self
                .describe_managed_table(table, version, cancellation)
                .await;
        }
        let schema = self.schema(table, version, cancellation).await?;
        let dataset = self
            .dataset_at(table, Some(schema.resolved_version), cancellation)
            .await?;
        let rows = match cancellable(
            async {
                dataset
                    .count_rows(None)
                    .await
                    .map_err(LanceError::lance("count rows"))
            },
            cancellation,
        )
        .await
        {
            Ok(rows) => RowCount::Exact(rows as u64),
            Err(LanceError::Cancelled) => return Err(LanceError::Cancelled),
            Err(error) => RowCount::Unknown {
                reason: self.describe_error(&error),
            },
        };
        let (data_size, column_stats) = self
            .data_size_and_columns(&dataset, &rows, cancellation)
            .await?;
        let index_count = match self
            .indexes(table, Some(schema.resolved_version), cancellation)
            .await
        {
            Ok(indexes) => Some(indexes.indices.len() as u64),
            Err(LanceError::Cancelled) => return Err(LanceError::Cancelled),
            Err(_) => None,
        };
        let manifest = dataset.manifest();
        let mut physical_rows = 0u64;
        let mut deleted_rows = 0u64;
        let mut data_file_count = 0u64;
        let mut deletion_file_count = 0u64;
        for fragment in manifest.fragments.iter() {
            physical_rows =
                physical_rows.saturating_add(fragment.physical_rows.unwrap_or(0) as u64);
            data_file_count = data_file_count.saturating_add(fragment.files.len() as u64);
            if let Some(deletion) = &fragment.deletion_file {
                deletion_file_count = deletion_file_count.saturating_add(1);
                deleted_rows =
                    deleted_rows.saturating_add(deletion.num_deleted_rows.unwrap_or(0) as u64);
            }
        }
        let storage_summary = Some(StorageSummary {
            physical_rows,
            deleted_rows,
            data_file_count,
            deletion_file_count,
            columns: column_stats,
        });
        Ok(TableOverview {
            table: schema.table.clone(),
            backend: self.backend(),
            resolved_version: schema.resolved_version,
            rows,
            data_size,
            storage_location: dataset.uri().to_owned(),
            last_updated: Some(dataset.version().timestamp),
            format_version: Some(manifest.data_storage_format.version.to_string()),
            fragment_count: Some(manifest.fragments.len() as u64),
            index_count,
            storage_summary,
            schema,
        })
    }

    pub(crate) fn is_managed(&self) -> bool {
        self.info
            .remote
            .as_ref()
            .is_some_and(|remote| remote.location.is_managed())
    }

    pub(crate) fn can_explain(&self) -> bool {
        self.capabilities
            .get(crate::model::CapabilityKind::Explain)
            .is_some_and(|cap| cap.state == crate::model::CapabilityState::Supported)
    }

    /// Overview of a managed LanceDB (`db://`) table from the server's own
    /// answers (count, statistics, version list). A managed table's storage
    /// belongs to the server, so it is never opened directly.
    async fn describe_managed_table(
        &self,
        table: &str,
        version: Option<u64>,
        cancellation: &CancellationToken,
    ) -> Result<TableOverview> {
        let schema = self.schema(table, version, cancellation).await?;
        let ResolvedTable::Embedded { table: handle, .. } = self
            .resolve_table(table, Some(schema.resolved_version), cancellation)
            .await?
        else {
            return Err(LanceError::invalid_input(
                "table",
                "managed LanceDB tables are opened through the server",
            ));
        };
        let resolved_version = schema.resolved_version;
        let rows_fut = async {
            match cancellable(
                async {
                    handle
                        .count_rows(None)
                        .await
                        .map_err(LanceError::lancedb("count rows"))
                },
                cancellation,
            )
            .await
            {
                Ok(rows) => Ok(RowCount::Exact(rows as u64)),
                Err(LanceError::Cancelled) => Err(LanceError::Cancelled),
                Err(error) => Ok(RowCount::Unknown {
                    reason: self.describe_error(&error),
                }),
            }
        };
        let versions_and_stats_fut = async {
            let versions = match self.versions(table, cancellation).await {
                Ok(list) => Some(list),
                Err(LanceError::Cancelled) => return Err(LanceError::Cancelled),
                Err(_) => None,
            };
            let head = versions
                .as_ref()
                .and_then(|list| list.versions.iter().map(|v| v.version).max());
            let last_updated = versions.as_ref().and_then(|list| {
                list.versions
                    .iter()
                    .find(|v| v.version == resolved_version)
                    .map(|v| v.timestamp)
            });
            // The statistics call has no version parameter: it describes the
            // latest version, so it is only used when that is what is shown.
            let (data_size, fragment_count) = if head == Some(resolved_version) {
                match cancellable(
                    async {
                        handle
                            .stats()
                            .await
                            .map_err(LanceError::lancedb("read table statistics"))
                    },
                    cancellation,
                )
                .await
                {
                    Ok(stats) => (
                        DataSize::Unknown {
                            reason: format!(
                                "managed LanceDB reports only the combined size of data and index files ({} bytes), not the data files alone",
                                stats.total_bytes
                            ),
                        },
                        Some(stats.fragment_stats.num_fragments as u64),
                    ),
                    Err(LanceError::Cancelled) => return Err(LanceError::Cancelled),
                    Err(error) => (
                        DataSize::Unknown {
                            reason: self.describe_error(&error),
                        },
                        None,
                    ),
                }
            } else {
                (
                    DataSize::Unknown {
                        reason:
                            "managed LanceDB reports table statistics for the latest version only"
                                .to_owned(),
                    },
                    None,
                )
            };
            Ok((last_updated, data_size, fragment_count))
        };
        let indexes_fut = async {
            match self
                .indexes(table, Some(resolved_version), cancellation)
                .await
            {
                Ok(indexes) => Ok(Some(indexes.indices.len() as u64)),
                Err(LanceError::Cancelled) => Err(LanceError::Cancelled),
                Err(_) => Ok(None),
            }
        };
        let (rows, (last_updated, data_size, fragment_count), index_count) =
            tokio::try_join!(rows_fut, versions_and_stats_fut, indexes_fut)?;
        Ok(TableOverview {
            table: schema.table.clone(),
            backend: self.backend(),
            resolved_version: schema.resolved_version,
            rows,
            data_size,
            storage_location: format!(
                "{}/{}",
                self.info.path.to_string_lossy().trim_end_matches('/'),
                schema.table
            ),
            last_updated,
            format_version: None,
            fragment_count,
            index_count,
            storage_summary: None,
            schema,
        })
    }

    /// A raw handle on `table` at `version` (head when `None`), for either backend.
    pub(crate) async fn dataset_at(
        &self,
        table: &str,
        version: Option<u64>,
        cancellation: &CancellationToken,
    ) -> Result<Dataset> {
        match self.resolve_table(table, version, cancellation).await? {
            ResolvedTable::Raw { dataset, .. } => Ok(dataset.as_ref().clone()),
            ResolvedTable::Embedded {
                table: handle,
                version,
                ..
            } => {
                cancellable(
                    async {
                        // The table's own handle carries the connection's
                        // object store (credentials, endpoint, region, plain
                        // HTTP opt-in). Reopening the URI bare drops them, so
                        // an S3-compatible bucket refused it; the bare open is
                        // only the fallback for a handle with no dataset.
                        let dataset = match handle.dataset() {
                            Some(native) => match native.get().await {
                                Ok(dataset) => dataset.as_ref().clone(),
                                Err(error) => {
                                    let uri =
                                        handle.uri().await.unwrap_or_else(|_| table.to_owned());
                                    return Err(self.open_table_error(&uri, &error));
                                }
                            },
                            None => {
                                let uri = handle
                                    .uri()
                                    .await
                                    .map_err(LanceError::lancedb("resolve table URI"))?;
                                Dataset::open(&uri)
                                    .await
                                    .map_err(|error| self.open_table_error(&uri, &error))?
                            }
                        };
                        if dataset.version_id() == version {
                            Ok(dataset)
                        } else {
                            dataset
                                .checkout_version(version)
                                .await
                                .map_err(LanceError::lance("check out table version"))
                        }
                    },
                    cancellation,
                )
                .await
            }
        }
    }
}

impl LanceAdapter {
    /// A failed table open that names the location and the reason. On a
    /// cloud connection the text is redacted and classified like every other
    /// remote failure, so rejected credentials still read as such.
    pub(crate) fn open_table_error(
        &self,
        uri: &str,
        error: &(dyn std::error::Error + 'static),
    ) -> LanceError {
        let reason = crate::remote::error_chain(error);
        match &self.redactor {
            Some(redactor) => {
                let message = redactor.redact(&format!("`{uri}`: {reason}"));
                LanceError::Remote {
                    operation: "open table dataset",
                    failure: crate::remote::classify(&message, None),
                    message,
                }
            }
            None => LanceError::OpenTable {
                path: uri.to_owned(),
                reason,
            },
        }
    }
    async fn data_size_and_columns(
        &self,
        dataset: &Dataset,
        rows: &RowCount,
        cancellation: &CancellationToken,
    ) -> Result<(DataSize, Vec<ColumnStorageStat>)> {
        let shared = Arc::new(dataset.clone());
        let stats = match cancellable(
            async {
                shared
                    .calculate_data_stats()
                    .await
                    .map_err(LanceError::lance("calculate data statistics"))
            },
            cancellation,
        )
        .await
        {
            Ok(stats) => stats,
            Err(LanceError::Cancelled) => return Err(LanceError::Cancelled),
            Err(error) => {
                return Ok((
                    DataSize::Unknown {
                        reason: self.describe_error(&error),
                    },
                    Vec::new(),
                ));
            }
        };
        let bytes = stats
            .fields
            .iter()
            .map(|field| field.bytes_on_disk)
            .sum::<u64>();
        if bytes == 0 && matches!(rows, RowCount::Exact(count) if *count > 0) {
            return Ok((
                DataSize::Unknown {
                    reason: "this storage format version does not report per-field sizes"
                        .to_owned(),
                },
                Vec::new(),
            ));
        }
        let lance_schema = dataset.schema();
        let mut by_name: std::collections::BTreeMap<String, u64> =
            std::collections::BTreeMap::new();
        for field_stat in &stats.fields {
            if field_stat.bytes_on_disk == 0 {
                continue;
            }
            let col_name = i32::try_from(field_stat.id)
                .ok()
                .and_then(|id| lance_schema.field_by_id(id))
                .map(|field| field.name.clone())
                .unwrap_or_else(|| format!("#{}", field_stat.id));
            *by_name.entry(col_name).or_insert(0) += field_stat.bytes_on_disk;
        }
        let mut columns: Vec<ColumnStorageStat> = by_name
            .into_iter()
            .map(|(column, col_bytes)| {
                let share_pct = if bytes > 0 {
                    (col_bytes as f64 / bytes as f64) * 100.0
                } else {
                    0.0
                };
                ColumnStorageStat {
                    column,
                    bytes_on_disk: col_bytes,
                    share_pct,
                }
            })
            .collect();
        columns.sort_by(|a, b| {
            b.bytes_on_disk
                .cmp(&a.bytes_on_disk)
                .then_with(|| a.column.cmp(&b.column))
        });
        Ok((DataSize::CurrentVersionDataFiles(bytes), columns))
    }
}

/// Prefix of [`schema_fingerprint`] values, so a stored fingerprint names its
/// encoding.
pub const SCHEMA_FINGERPRINT_PREFIX: &str = "sha256:schema-v1:";

/// A stable fingerprint of a table's Arrow schema: SHA-256 over each
/// top-level field's name, tagged data type (children included) and
/// nullability, in schema order. Top-level field and schema metadata are left
/// out because Lance records storage details there that differ between
/// writers of the same logical schema. Equal fingerprints mean equal column
/// names, types and order; they say nothing about the data.
pub fn schema_fingerprint(schema: &arrow_schema::Schema) -> String {
    let mut digest = crate::hashing::DigestWriter::new();
    digest.text(SCHEMA_FINGERPRINT_PREFIX);
    digest.u64(schema.fields().len() as u64);
    for field in schema.fields() {
        digest.text(field.name());
        digest.data_type(field.data_type());
        digest.u64(u64::from(field.is_nullable()));
    }
    format!("{SCHEMA_FINGERPRINT_PREFIX}{}", digest.hex())
}

#[cfg(test)]
mod fingerprint_tests {
    use std::collections::HashMap;

    use arrow_schema::{DataType, Field, Schema};

    use super::*;

    fn schema(fields: Vec<Field>) -> Schema {
        Schema::new(fields)
    }

    #[test]
    fn fingerprint_ignores_metadata_but_not_names_types_order_or_nullability() {
        let base = schema(vec![
            Field::new("id", DataType::Utf8, false),
            Field::new("score", DataType::Float32, true),
        ]);
        let fingerprint = schema_fingerprint(&base);
        assert!(fingerprint.starts_with(SCHEMA_FINGERPRINT_PREFIX));
        let with_metadata = Schema::new_with_metadata(
            vec![
                Field::new("id", DataType::Utf8, false)
                    .with_metadata(HashMap::from([("k".into(), "v".into())])),
                Field::new("score", DataType::Float32, true),
            ],
            HashMap::from([("writer".into(), "x".into())]),
        );
        assert_eq!(schema_fingerprint(&with_metadata), fingerprint);
        for changed in [
            schema(vec![
                Field::new("score", DataType::Float32, true),
                Field::new("id", DataType::Utf8, false),
            ]),
            schema(vec![
                Field::new("id", DataType::Utf8, true),
                Field::new("score", DataType::Float32, true),
            ]),
            schema(vec![
                Field::new("id", DataType::Utf8, false),
                Field::new("score", DataType::Float64, true),
            ]),
            schema(vec![
                Field::new("key", DataType::Utf8, false),
                Field::new("score", DataType::Float32, true),
            ]),
        ] {
            assert_ne!(schema_fingerprint(&changed), fingerprint);
        }
    }
}
