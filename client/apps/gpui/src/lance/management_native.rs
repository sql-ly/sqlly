use std::collections::BTreeMap;
use std::sync::Arc;

use sqlly_core::{ConnectionProfile, DisplayMessage, ResultColumn};
use sqlly_lance::mutation::MutationIntent;
use sqlly_lance::transfer::{
    self, ExportOptions, ImportInspectionOptions, ImportOptions, ImportReview as TransferReview,
    PlannedImport, RejectionPolicy, TransferFormat, TransferProgress, TransferWarning,
};
use sqlly_lance::{CancellationToken, LanceAdapter, SchemaMetadata};
use sqlly_services::QueryExecutor;
use tokio::sync::Mutex;

use super::management::query_source::{QUERY_IMPORT_FILE, stage_query_rows};
use super::management_backend::{
    ColumnMapping, DetectedClass, ExportFormat, ExportReceipt, ExportRequest, ImportFormat,
    ImportPreparationOptions, ImportReject, ImportReview, ImportReviewRequest, ImportSource,
    LanceTransferBackend, ManagementError, ManagementResult, MappingStatus, PreparedImport,
    ReviewedColumnMapping, TransferProgressCell, cached_read_adapter, cached_writable_adapter,
};
use super::time_machine::LanceHistoryBackend;

pub struct NativeTransferBackend {
    profile: ConnectionProfile,
    read_adapter: Mutex<Option<LanceAdapter>>,
    write_adapter: Mutex<Option<LanceAdapter>>,
    plans: std::sync::Mutex<BTreeMap<String, PlannedImport>>,
    queries: Arc<dyn QueryExecutor>,
}

impl NativeTransferBackend {
    pub fn new(profile: ConnectionProfile) -> Self {
        Self::with_queries(
            profile,
            Arc::new(sqlly_services::DefaultQueryExecutor::new()),
        )
    }

    /// A backend whose query-result imports run through `queries`.
    pub fn with_queries(profile: ConnectionProfile, queries: Arc<dyn QueryExecutor>) -> Self {
        Self {
            profile,
            read_adapter: Mutex::new(None),
            write_adapter: Mutex::new(None),
            plans: std::sync::Mutex::new(BTreeMap::new()),
            queries,
        }
    }

    async fn adapter(
        &self,
        writable: bool,
        cancellation: &CancellationToken,
    ) -> ManagementResult<LanceAdapter> {
        if writable {
            cached_writable_adapter(&self.write_adapter, &self.profile, cancellation).await
        } else {
            cached_read_adapter(&self.read_adapter, &self.profile, cancellation).await
        }
    }

    async fn run_review_import(
        &self,
        request: ImportReviewRequest,
        progress: Option<TransferProgressCell>,
        cancellation: CancellationToken,
    ) -> ManagementResult<ImportReview> {
        let adapter = self.adapter(true, &cancellation).await?;
        let target_schema = adapter
            .schema(&request.target_table, None, &cancellation)
            .await
            .map_err(ManagementError::from_lance)?;
        if target_schema.table != request.target_table {
            return Err(ManagementError::detected(
                DetectedClass::InvalidInput,
                "lance.management.error_import_target_changed",
            ));
        }
        // A query source is staged as JSON Lines in a folder that lives until
        // the import is planned; the planned append holds its rows in memory.
        let staging;
        let (root, path, format) = match &request.source {
            ImportSource::File { path, format } => (
                path.parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                    .unwrap_or_else(|| std::path::Path::new("."))
                    .to_path_buf(),
                path.file_name()
                    .ok_or_else(|| {
                        ManagementError::detected(
                            DetectedClass::InvalidInput,
                            "lance.management.error_import_source_not_file",
                        )
                    })?
                    .into(),
                import_format(*format),
            ),
            ImportSource::Query(source) => {
                staging = tempfile::tempdir()
                    .map_err(|error| ManagementError::failed(error.to_string()))?;
                stage_query_rows(self.queries.as_ref(), source, staging.path(), &cancellation)
                    .await?;
                (
                    staging.path().to_path_buf(),
                    std::path::PathBuf::from(QUERY_IMPORT_FILE),
                    TransferFormat::JsonLines,
                )
            }
        };
        let path: &std::path::Path = path.as_ref();
        let inspection = transfer::inspect_import(
            &root,
            path,
            format,
            ImportInspectionOptions::default(),
            &cancellation,
            progress_reporter(progress.as_ref()),
        )
        .map_err(ManagementError::from_lance)?;
        let mapping = if request.mapping.is_empty() {
            inspection.identity_mapping()
        } else {
            request
                .mapping
                .iter()
                .map(|mapping| transfer::ImportColumnMapping {
                    source: mapping.source.clone(),
                    target: mapping.target.clone(),
                })
                .collect::<Vec<_>>()
        };
        let source_schema = inspection.source_schema.clone();
        let mappings_for_review = mapping.clone();
        let reviewed = inspection
            .review(TransferReview {
                table: request.target_table.clone(),
                schema: target_schema.arrow_schema.clone(),
                mapping,
                rejection_policy: RejectionPolicy::QuarantineRows,
            })
            .map_err(ManagementError::from_lance)?;
        let reviewed_id = reviewed.inspection_id().to_string();
        let import_options = ImportOptions {
            rejection_detail_limit: request.reject_limit,
            ..ImportOptions::default()
        };
        let planned = transfer::plan_import(
            &reviewed,
            import_options,
            &cancellation,
            progress_reporter(progress.as_ref()),
        )
        .map_err(ManagementError::from_lance)?;
        if !planned.report.is_ready() {
            return Err(match &planned.report.failure {
                Some(failure) => ManagementError::failed(failure.clone()),
                None => ManagementError::detected_message(
                    DetectedClass::Failed,
                    crate::localization::deferred(
                        "lance.management.error_import_not_ready",
                        &[("status", format!("{:?}", planned.report.status))],
                    ),
                ),
            });
        }
        // Deferred messages are resolved on the UI thread in the active language.
        let warnings = planned
            .report
            .warnings
            .iter()
            .map(|warning| {
                import_warning_message(
                    warning,
                    planned.report.rejected_rows,
                    planned.report.accepted_rows,
                )
            })
            .collect::<Vec<_>>();
        let review = ImportReview {
            review_id: reviewed_id.clone(),
            request: request.clone(),
            source_schema: result_columns_from_arrow(&source_schema),
            target_schema: result_columns(&target_schema),
            mapping: mapping_statuses(
                &request.mapping,
                mappings_for_review,
                &source_schema,
                &target_schema,
                format,
            ),
            rejects: planned
                .report
                .rejections
                .iter()
                .map(|rejection| ImportReject {
                    row_number: Some(rejection.row),
                    column: rejection.column.clone(),
                    value: None,
                    reason: rejection.message.clone(),
                })
                .collect(),
            total_rows: Some(planned.report.source_rows),
            accepted_rows: Some(planned.report.accepted_rows),
            rejected_rows: Some(planned.report.rejected_rows),
            rejects_truncated: planned.report.rejection_details_truncated,
            lossy_csv: format == TransferFormat::Csv,
            warnings,
        };
        if let Ok(mut plans) = self.plans.lock() {
            plans.clear();
            plans.insert(reviewed_id, planned);
        }
        Ok(review)
    }

    async fn run_export(
        &self,
        request: ExportRequest,
        progress: Option<TransferProgressCell>,
        cancellation: CancellationToken,
    ) -> ManagementResult<ExportReceipt> {
        if request.overwrite {
            return Err(ManagementError::detected(
                DetectedClass::Unsupported,
                "lance.management.error_export_no_overwrite",
            ));
        }
        let adapter = self.adapter(false, &cancellation).await?;
        let source = adapter
            .open_export_source(
                &request.table,
                request.version,
                &request.scope,
                cancellation.clone(),
            )
            .await
            .map_err(ManagementError::from_lance)?;
        let resolved_version = source.resolved_version.ok_or_else(|| {
            ManagementError::detected(
                DetectedClass::Failed,
                "lance.management.error_export_no_version",
            )
        })?;
        let root = request
            .destination
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."));
        let path = request.destination.file_name().ok_or_else(|| {
            ManagementError::detected(
                DetectedClass::InvalidInput,
                "lance.management.error_export_destination_not_file",
            )
        })?;
        let format = export_format(request.format);
        let report = transfer::export_batches(
            root,
            path,
            format,
            source.schema,
            source.stream,
            ExportOptions {
                include_score_fields: request.include_score_fields,
                ..ExportOptions::default()
            },
            &cancellation,
            progress_reporter(progress.as_ref()),
        )
        .await
        .map_err(ManagementError::from_lance)?;
        if !report.is_complete() {
            if report.status == transfer::ExportStatus::Cancelled {
                return Err(ManagementError::Cancelled);
            }
            let reason = match report.status {
                transfer::ExportStatus::RowLimitReached => crate::localization::deferred(
                    "lance.management.error_export_row_limit",
                    &[
                        ("limit", transfer::DEFAULT_TRANSFER_MAX_ROWS.to_string()),
                        ("rows", report.rows.to_string()),
                        (
                            "path",
                            report
                                .path
                                .as_ref()
                                .unwrap_or(&request.destination)
                                .display()
                                .to_string(),
                        ),
                    ],
                ),
                transfer::ExportStatus::ByteLimitReached => crate::localization::deferred(
                    "lance.management.error_export_byte_limit",
                    &[
                        ("limit", transfer::DEFAULT_TRANSFER_MAX_BYTES.to_string()),
                        ("rows", report.rows.to_string()),
                    ],
                ),
                transfer::ExportStatus::Cancelled => unreachable!("cancellation was handled"),
                transfer::ExportStatus::Completed => {
                    unreachable!("completion was checked before matching")
                }
            };
            return Err(ManagementError::detected_message(
                DetectedClass::Failed,
                reason,
            ));
        }
        Ok(ExportReceipt {
            table: request.table,
            format: request.format,
            destination: report.path.unwrap_or(request.destination),
            resolved_version,
            rows_written: report.rows,
            bytes_written: Some(report.bytes),
            omitted_columns: report.omitted_columns,
            lossy_csv: report
                .warnings
                .iter()
                .any(|warning| warning.code == "csv_lossy"),
            warnings: report
                .warnings
                .into_iter()
                .filter(|warning| warning.code != "csv_lossy")
                .map(|warning| warning.message)
                .collect(),
        })
    }
}

fn progress_reporter(
    cell: Option<&TransferProgressCell>,
) -> impl FnMut(TransferProgress) + Send + use<> {
    let cell = cell.cloned();
    move |progress| {
        if let Some(cell) = &cell
            && let Ok(mut slot) = cell.lock()
        {
            *slot = Some(progress);
        }
    }
}

#[async_trait::async_trait]
impl LanceTransferBackend for NativeTransferBackend {
    async fn review_import(
        &self,
        request: ImportReviewRequest,
        cancellation: CancellationToken,
    ) -> ManagementResult<ImportReview> {
        self.run_review_import(request, None, cancellation).await
    }

    async fn review_import_with_progress(
        &self,
        request: ImportReviewRequest,
        progress: Option<TransferProgressCell>,
        cancellation: CancellationToken,
    ) -> ManagementResult<ImportReview> {
        self.run_review_import(request, progress, cancellation)
            .await
    }

    async fn prepare_import(
        &self,
        review: ImportReview,
        options: ImportPreparationOptions,
        cancellation: CancellationToken,
    ) -> ManagementResult<PreparedImport> {
        if cancellation.is_cancelled() {
            return Err(ManagementError::Cancelled);
        }
        if review.lossy_csv && !options.accept_lossy_csv {
            return Err(ManagementError::detected(
                DetectedClass::InvalidInput,
                "lance.management.error_import_lossy_csv_unacknowledged",
            ));
        }
        if review.rejected_rows.unwrap_or(0) > 0 && !options.accept_rejects {
            return Err(ManagementError::detected(
                DetectedClass::InvalidInput,
                "lance.management.error_import_rejects_unaccepted",
            ));
        }
        if review.has_blocking_mapping() {
            return Err(ManagementError::detected(
                DetectedClass::InvalidInput,
                "lance.management.error_import_mapping_blocking",
            ));
        }
        let planned = self
            .plans
            .lock()
            .ok()
            .and_then(|mut plans| plans.remove(&review.review_id))
            .ok_or_else(|| {
                ManagementError::detected(
                    DetectedClass::InvalidInput,
                    "lance.management.error_import_review_consumed",
                )
            })?;
        let (report, intent) = planned.into_parts();
        let Some(MutationIntent::Append { batches, .. }) = intent else {
            return Err(ManagementError::detected(
                DetectedClass::Failed,
                "lance.management.error_import_no_append_plan",
            ));
        };
        Ok(PreparedImport {
            review_id: review.review_id,
            batches,
            accepted_rows: report.accepted_rows,
            rejected_rows: report.rejected_rows,
        })
    }

    async fn export(
        &self,
        request: ExportRequest,
        cancellation: CancellationToken,
    ) -> ManagementResult<ExportReceipt> {
        self.run_export(request, None, cancellation).await
    }

    async fn export_with_progress(
        &self,
        request: ExportRequest,
        progress: Option<TransferProgressCell>,
        cancellation: CancellationToken,
    ) -> ManagementResult<ExportReceipt> {
        self.run_export(request, progress, cancellation).await
    }

    fn clear_pending_plans(&self) {
        if let Ok(mut plans) = self.plans.lock() {
            plans.clear();
        }
    }

    async fn table_columns(
        &self,
        table: &str,
        version: Option<u64>,
        cancellation: CancellationToken,
    ) -> ManagementResult<Vec<ResultColumn>> {
        let schema = self
            .adapter(false, &cancellation)
            .await?
            .schema(table, version, &cancellation)
            .await
            .map_err(ManagementError::from_lance)?;
        Ok(result_columns(&schema))
    }
}

pub struct NativeHistoryBackend {
    profile: ConnectionProfile,
    adapter: Mutex<Option<LanceAdapter>>,
}

impl NativeHistoryBackend {
    pub fn new(profile: ConnectionProfile) -> Self {
        Self {
            profile,
            adapter: Mutex::new(None),
        }
    }

    async fn adapter(&self, cancellation: &CancellationToken) -> ManagementResult<LanceAdapter> {
        cached_read_adapter(&self.adapter, &self.profile, cancellation).await
    }
}

#[async_trait::async_trait]
impl LanceHistoryBackend for NativeHistoryBackend {
    async fn versions(
        &self,
        table: &str,
        cancellation: CancellationToken,
    ) -> ManagementResult<sqlly_lance::VersionList> {
        self.adapter(&cancellation)
            .await?
            .versions(table, &cancellation)
            .await
            .map_err(ManagementError::from_lance)
    }

    async fn schema(
        &self,
        table: &str,
        version: u64,
        cancellation: CancellationToken,
    ) -> ManagementResult<Vec<ResultColumn>> {
        let schema = self
            .adapter(&cancellation)
            .await?
            .schema(table, Some(version), &cancellation)
            .await
            .map_err(ManagementError::from_lance)?;
        Ok(result_columns(&schema))
    }
}

fn result_columns(schema: &SchemaMetadata) -> Vec<ResultColumn> {
    result_columns_from_arrow(&schema.arrow_schema)
}

fn result_columns_from_arrow(schema: &sqlly_lance::SchemaRef) -> Vec<ResultColumn> {
    schema
        .fields()
        .iter()
        .map(|field| sqlly_engines::lance::arrow::result_column(field))
        .collect()
}

fn mapping_statuses(
    requested: &[ColumnMapping],
    mappings: Vec<transfer::ImportColumnMapping>,
    source_schema: &sqlly_lance::SchemaRef,
    target: &SchemaMetadata,
    format: TransferFormat,
) -> Vec<ReviewedColumnMapping> {
    let mappings = if requested.is_empty() {
        mappings
    } else {
        requested
            .iter()
            .map(|mapping| transfer::ImportColumnMapping {
                source: mapping.source.clone(),
                target: mapping.target.clone(),
            })
            .collect()
    };
    mappings
        .into_iter()
        .map(|mapping| {
            let source = transfer::source_field(source_schema, &mapping.source);
            let target = target.arrow_schema.field_with_name(&mapping.target).ok();
            let status = match (source, target) {
                (None, _) => MappingStatus::MissingSource,
                (_, None) => MappingStatus::MissingTarget,
                // CSV holds vectors and lists as text by design; the import
                // reads that text back, so it is a lossy match, not a clash.
                (Some(source), Some(target))
                    if source.data_type() != target.data_type()
                        && !(format == TransferFormat::Csv
                            && csv_reads_back(target.data_type())) =>
                {
                    MappingStatus::TypeMismatch
                }
                (_, Some(target))
                    if format == TransferFormat::Csv && csv_may_lose(target.data_type()) =>
                {
                    MappingStatus::Lossy
                }
                _ => MappingStatus::Mapped,
            };
            ReviewedColumnMapping {
                source: mapping.source,
                target: Some(mapping.target),
                source_type: source.map(|field| field.data_type().to_string()),
                target_type: target.map(|field| field.data_type().to_string()),
                status,
            }
        })
        .collect()
}

/// Whether a CSV round trip can change values of this column type: nested,
/// binary and vector values do not survive CSV exactly; text, numbers,
/// booleans and dates do.
fn csv_may_lose(data_type: &sqlly_lance::DataType) -> bool {
    use sqlly_lance::DataType;
    matches!(
        data_type,
        DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
            | DataType::FixedSizeBinary(_)
            | DataType::List(_)
            | DataType::LargeList(_)
            | DataType::ListView(_)
            | DataType::LargeListView(_)
            | DataType::FixedSizeList(_, _)
            | DataType::Struct(_)
            | DataType::Map(_, _)
            | DataType::Union(_, _)
    )
}

/// Whether an import reads this nested type back from the JSON text CSV
/// holds it as. Whole binary columns are written as hex and not read back, and
/// the JSON reader has no dictionaries, sorted maps or exported durations.
fn csv_reads_back(data_type: &sqlly_lance::DataType) -> bool {
    use sqlly_lance::DataType;
    fn is_readable(data_type: &DataType) -> bool {
        match data_type {
            DataType::Dictionary(_, _) | DataType::Duration(_) | DataType::Union(_, _) => false,
            nested if nested.is_nested() => csv_reads_back(nested),
            _ => true,
        }
    }
    match data_type {
        DataType::List(item) | DataType::LargeList(item) | DataType::FixedSizeList(item, _) => {
            is_readable(item.data_type())
        }
        DataType::Struct(fields) => fields.iter().all(|field| is_readable(field.data_type())),
        DataType::Map(entries, sorted) => !sorted && is_readable(entries.data_type()),
        _ => false,
    }
}

fn import_format(format: ImportFormat) -> TransferFormat {
    match format {
        ImportFormat::Csv => TransferFormat::Csv,
        ImportFormat::Json => TransferFormat::JsonLines,
        ImportFormat::Parquet => TransferFormat::Parquet,
        ImportFormat::ArrowIpc => TransferFormat::ArrowIpc,
    }
}

fn export_format(format: ExportFormat) -> TransferFormat {
    match format {
        ExportFormat::Csv => TransferFormat::Csv,
        ExportFormat::Json => TransferFormat::JsonLines,
        ExportFormat::Parquet => TransferFormat::Parquet,
        ExportFormat::ArrowIpc => TransferFormat::ArrowIpc,
    }
}

/// A deferred import review warning resolved on the UI thread in the active
/// language. The engine's warnings carry a stable code; one this build has no
/// text for keeps the engine's message.
fn import_warning_message(
    warning: &TransferWarning,
    rejected: u64,
    accepted: u64,
) -> DisplayMessage {
    match warning.code.as_str() {
        "sampled_schema" => {
            crate::localization::deferred_text("lance.import.warning_sampled_schema")
        }
        "csv_lossy" => crate::localization::deferred_text("lance.import.warning_csv_lossy"),
        "partial_import" => crate::localization::deferred(
            "lance.import.warning_partial_import",
            &[
                ("rejected", rejected.to_string()),
                ("accepted", accepted.to_string()),
            ],
        ),
        _ => DisplayMessage::raw(warning.message.clone()),
    }
}

#[cfg(test)]
mod import_warning_tests {
    use super::*;

    #[test]
    fn only_nested_binary_and_vector_columns_lose_data_through_csv() {
        use sqlly_lance::{DataType, Field};
        use std::sync::Arc;
        assert!(!csv_may_lose(&DataType::Utf8));
        assert!(!csv_may_lose(&DataType::Int64));
        assert!(!csv_may_lose(&DataType::Float32));
        assert!(!csv_may_lose(&DataType::Boolean));
        assert!(csv_may_lose(&DataType::Binary));
        let item = Arc::new(Field::new("item", DataType::Float32, true));
        assert!(csv_may_lose(&DataType::FixedSizeList(item.clone(), 8)));
        assert!(csv_may_lose(&DataType::List(item)));
    }

    #[test]
    fn only_types_the_json_reader_knows_come_back_from_csv() {
        use sqlly_lance::{DataType, Field};
        use std::sync::Arc;
        let list = |item: DataType| DataType::List(Arc::new(Field::new("item", item, true)));
        assert!(csv_reads_back(&list(DataType::Float32)));
        assert!(csv_reads_back(&list(list(DataType::Utf8))));
        assert!(!csv_reads_back(&DataType::Binary));
        // Inside a list, the JSON reader takes the hex itself.
        assert!(csv_reads_back(&list(DataType::Binary)));
        let words = DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8));
        assert!(!csv_reads_back(&list(words.clone())));
        let pair = |kind| DataType::Struct(vec![Field::new("a", kind, true)].into());
        assert!(csv_reads_back(&pair(DataType::Utf8)));
        assert!(!csv_reads_back(&list(pair(words))));
    }

    #[test]
    fn known_import_warnings_use_the_catalog() {
        let sampled = TransferWarning {
            code: "sampled_schema".into(),
            message: "engine text".into(),
        };
        assert_eq!(
            crate::localization::message(import_warning_message(&sampled, 0, 5)),
            crate::localization::text("lance.import.warning_sampled_schema")
        );
        let partial = TransferWarning {
            code: "partial_import".into(),
            message: "engine text".into(),
        };
        let text = crate::localization::message(import_warning_message(&partial, 2, 3));
        assert!(text.contains('2') && text.contains('3'), "{text}");
        let other = TransferWarning {
            code: "something_new".into(),
            message: "engine text".into(),
        };
        assert_eq!(
            crate::localization::message(import_warning_message(&other, 0, 0)),
            "engine text"
        );
    }
}
