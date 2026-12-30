use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use arrow::buffer::NullBuffer;
use arrow_array::{Array, ArrayRef, RecordBatch, StructArray, make_array};
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::csv_nested::{CellErrors, VectorDetector, is_nested, parse_cells};
use super::paths::{FileFingerprint, canonical_root, fingerprint, input_path};
use super::reader::SourceReader;
use super::schema::{validate_schema, validate_table, validate_vector_mapping};
use super::validation::{
    BatchValidation, RejectionLog, filter_valid_rows, logical_batch_memory_bytes,
    validate_batch_arrays, validate_import_options, validate_import_rows,
    validate_inspection_options,
};
use super::{
    DEFAULT_IMPORT_REJECTION_DETAILS, DEFAULT_IMPORT_SAMPLE_ROWS, DEFAULT_TRANSFER_BATCH_ROWS,
    DEFAULT_TRANSFER_MAX_BYTES, DEFAULT_TRANSFER_MAX_ROWS, DEFAULT_TRANSFER_MEMORY_BYTES,
    NEXT_TRANSFER_ID, TransferFormat, TransferPhase, TransferProgress, TransferWarning,
    arrow_error, invalid,
};
use crate::error::{LanceError, Result};
use crate::mutation::{MAX_MUTATION_BATCHES, MutationIntent};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImportInspectionOptions {
    pub sample_rows: usize,
    pub batch_rows: usize,
    pub max_file_bytes: u64,
    pub csv_has_header: bool,
    pub csv_delimiter: u8,
}

impl Default for ImportInspectionOptions {
    fn default() -> Self {
        Self {
            sample_rows: DEFAULT_IMPORT_SAMPLE_ROWS,
            batch_rows: DEFAULT_TRANSFER_BATCH_ROWS,
            max_file_bytes: DEFAULT_TRANSFER_MAX_BYTES,
            csv_has_header: true,
            csv_delimiter: b',',
        }
    }
}

#[derive(Debug, Clone)]
pub struct ImportInspection {
    pub inspection_id: u64,
    pub path: PathBuf,
    pub format: TransferFormat,
    pub source_schema: SchemaRef,
    pub suggested_schema: SchemaRef,
    pub sample: Vec<RecordBatch>,
    pub sampled_rows: u64,
    pub source_bytes: u64,
    pub warnings: Vec<TransferWarning>,
    pub(super) root: PathBuf,
    pub(super) fingerprint: FileFingerprint,
    pub(super) options: ImportInspectionOptions,
}

impl ImportInspection {
    pub fn identity_mapping(&self) -> Vec<ImportColumnMapping> {
        self.suggested_schema
            .fields()
            .iter()
            .map(|field| ImportColumnMapping {
                source: field.name().clone(),
                target: field.name().clone(),
            })
            .collect()
    }

    /// The suggested schema with vector columns for a new table: CSV text
    /// columns where every cell is empty or a number array of one length. A
    /// column that is empty in the sample but not in the file becomes text.
    /// The whole file is read, because a guess from the sample would reject
    /// or lose later rows that hold something else.
    pub fn schema_with_vectors(&self, cancellation: &CancellationToken) -> Result<SchemaRef> {
        if self.format != TransferFormat::Csv {
            return Ok(self.suggested_schema.clone());
        }
        let mut detector = VectorDetector::new(&self.source_schema);
        for batch in &self.sample {
            detector.observe(batch);
        }
        if !detector.is_undecided() {
            return Ok(self.suggested_schema.clone());
        }
        let text = self
            .source_schema
            .fields()
            .iter()
            .map(|field| Field::new(field.name(), DataType::Utf8, true))
            .collect::<Vec<_>>();
        let mut reader = SourceReader::open_configured(
            &self.path,
            self.format,
            Arc::new(Schema::new(text)),
            self.options.batch_rows,
            self.options,
            None,
            0,
        )?;
        while detector.is_undecided() {
            if cancellation.is_cancelled() {
                return Err(LanceError::Cancelled);
            }
            match reader.next() {
                Ok(Some(batch)) => detector.observe(&batch),
                Ok(None) => return Ok(detector.apply(&self.suggested_schema)),
                // The import stops at the same row and reports it.
                Err(_) => return Ok(self.suggested_schema.clone()),
            }
        }
        Ok(detector.apply(&self.suggested_schema))
    }

    pub fn review(self, review: ImportReview) -> Result<ReviewedImport> {
        validate_table(review.table.as_str())?;
        validate_schema(&review.schema, "schema")?;
        validate_schema(&self.source_schema, "source_schema")?;
        if review.mapping.len() != review.schema.fields().len() {
            return Err(invalid(
                "mapping",
                "each reviewed target field must have exactly one source mapping",
            ));
        }
        let mut targets = HashSet::new();
        for mapping in &review.mapping {
            if !targets.insert(mapping.target.as_str()) {
                return Err(invalid(
                    "mapping",
                    format!("duplicate target column `{}`", mapping.target),
                ));
            }
            let target = review
                .schema
                .field_with_name(&mapping.target)
                .map_err(|_| invalid("mapping", format!("unknown target `{}`", mapping.target)))?;
            let source = source_field(&self.source_schema, &mapping.source).ok_or_else(|| {
                invalid("mapping", format!("unknown source `{}`", mapping.source))
            })?;
            validate_vector_mapping(&mapping.source, source.data_type(), target.data_type())?;
        }
        Ok(ReviewedImport {
            inspection: self,
            review,
        })
    }
}

/// One target column and where its values come from. `source` is a
/// top-level source column, or a dotted path into struct columns
/// (`meta.author`) that lifts a nested field into a top-level target. An
/// exact top-level name always wins over a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportColumnMapping {
    pub source: String,
    pub target: String,
}

/// Resolves a mapping source by exact top-level name, then by struct path.
pub fn source_field<'a>(schema: &'a Schema, source: &str) -> Option<&'a Field> {
    if let Ok(field) = schema.field_with_name(source) {
        return Some(field);
    }
    let mut parts = source.split('.');
    let mut field = schema.field_with_name(parts.next()?).ok()?;
    for part in parts {
        let DataType::Struct(children) = field.data_type() else {
            return None;
        };
        field = children.iter().find(|child| child.name() == part)?;
    }
    Some(field)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectionPolicy {
    RejectImport,
    QuarantineRows,
}

#[derive(Debug, Clone)]
pub struct ImportReview {
    pub table: String,
    pub schema: SchemaRef,
    pub mapping: Vec<ImportColumnMapping>,
    pub rejection_policy: RejectionPolicy,
}

#[derive(Debug, Clone)]
pub struct ReviewedImport {
    pub(super) inspection: ImportInspection,
    pub(super) review: ImportReview,
}

impl ReviewedImport {
    pub fn inspection_id(&self) -> u64 {
        self.inspection.inspection_id
    }

    pub fn table(&self) -> &str {
        &self.review.table
    }

    pub fn schema(&self) -> &SchemaRef {
        &self.review.schema
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImportOptions {
    pub max_rows: u64,
    pub max_file_bytes: u64,
    pub max_memory_bytes: usize,
    pub batch_rows: usize,
    pub rejection_detail_limit: usize,
}

impl Default for ImportOptions {
    fn default() -> Self {
        Self {
            max_rows: DEFAULT_TRANSFER_MAX_ROWS,
            max_file_bytes: DEFAULT_TRANSFER_MAX_BYTES,
            max_memory_bytes: DEFAULT_TRANSFER_MEMORY_BYTES,
            batch_rows: DEFAULT_TRANSFER_BATCH_ROWS,
            rejection_detail_limit: DEFAULT_IMPORT_REJECTION_DETAILS,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportStatus {
    Ready,
    ReadyWithRejections,
    Rejected,
    RowLimitReached,
    MemoryLimitReached,
    Cancelled,
    Aborted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectionReason {
    NullViolation,
    VectorDimension,
    NonFiniteVector,
    InvalidValue,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportRejection {
    pub row: u64,
    pub column: Option<String>,
    pub reason: RejectionReason,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportReport {
    pub inspection_id: u64,
    pub status: ImportStatus,
    pub source_rows: u64,
    pub accepted_rows: u64,
    pub rejected_rows: u64,
    pub quarantined_rows: u64,
    pub batches: u64,
    pub memory_bytes: u64,
    pub source_bytes: u64,
    pub rejections: Vec<ImportRejection>,
    pub rejection_details_truncated: bool,
    pub failure: Option<String>,
    pub warnings: Vec<TransferWarning>,
}

impl ImportReport {
    pub fn is_ready(&self) -> bool {
        matches!(
            self.status,
            ImportStatus::Ready | ImportStatus::ReadyWithRejections
        )
    }
}

#[derive(Debug)]
pub struct PlannedImport {
    pub report: ImportReport,
    intent: Option<MutationIntent>,
}

impl PlannedImport {
    pub fn mutation_intent(&self) -> Option<&MutationIntent> {
        self.intent.as_ref()
    }

    pub fn into_mutation_intent(self) -> Result<MutationIntent> {
        self.intent.ok_or_else(|| {
            invalid(
                "import",
                format!(
                    "import {:?} is not ready: {:?}",
                    self.report.inspection_id, self.report.status
                ),
            )
        })
    }

    pub fn into_parts(self) -> (ImportReport, Option<MutationIntent>) {
        (self.report, self.intent)
    }
}

pub fn inspect_import<F>(
    root: impl AsRef<Path>,
    path: impl AsRef<Path>,
    format: TransferFormat,
    options: ImportInspectionOptions,
    cancellation: &CancellationToken,
    mut progress: F,
) -> Result<ImportInspection>
where
    F: FnMut(TransferProgress),
{
    validate_inspection_options(options)?;
    let root = canonical_root(root.as_ref())?;
    let (path, fingerprint) = input_path(&root, path.as_ref(), options.max_file_bytes)?;
    let (source_schema, mut reader) =
        SourceReader::open_with_schema(&path, format, options.batch_rows, options)?;
    validate_schema(&source_schema, "source_schema")?;
    let mut sample = Vec::new();
    let mut sampled_rows = 0_u64;
    let mut sampled_batches = 0_u64;
    let mut sampled_memory = 0_usize;
    while sampled_rows < options.sample_rows as u64 {
        if cancellation.is_cancelled() {
            return Err(LanceError::Cancelled);
        }
        let Some(batch) = reader
            .next()
            .map_err(|message| invalid("source", message))?
        else {
            break;
        };
        if format == TransferFormat::ArrowIpc {
            validate_batch_arrays(&batch).map_err(|error| invalid("source", error.to_string()))?;
        }
        let batch_rows = batch.num_rows();
        if batch_rows == 0 {
            continue;
        }
        let remaining = options.sample_rows - sampled_rows as usize;
        let take = remaining.min(batch_rows);
        if take > 0 {
            let (chunk, slice_parent) = if take == batch_rows {
                (batch, None)
            } else {
                let parent_bytes = batch.get_array_memory_size();
                (batch.slice(0, take), Some((batch_rows, parent_bytes)))
            };
            sampled_memory += logical_batch_memory_bytes(&chunk, slice_parent);
            sample.push(chunk);
            sampled_rows += take as u64;
            sampled_batches += 1;
            progress(TransferProgress {
                phase: TransferPhase::Inspect,
                rows: sampled_rows,
                bytes: sampled_memory as u64,
                batches: sampled_batches,
            });
        }
        if take < batch_rows {
            break;
        }
    }
    let mut warnings = if matches!(format, TransferFormat::Csv | TransferFormat::JsonLines) {
        vec![TransferWarning::new(
            "sampled_schema",
            "The suggested schema comes from a bounded sample and must be reviewed before an append can be planned.",
        )]
    } else {
        Vec::new()
    };
    if format == TransferFormat::Csv {
        warnings.push(TransferWarning::csv_lossy());
    }
    Ok(ImportInspection {
        inspection_id: NEXT_TRANSFER_ID.fetch_add(1, Ordering::Relaxed),
        path,
        format,
        source_schema: source_schema.clone(),
        suggested_schema: source_schema,
        sample,
        sampled_rows,
        source_bytes: fingerprint.len,
        warnings,
        root,
        fingerprint,
        options,
    })
}

pub fn plan_import<F>(
    reviewed: &ReviewedImport,
    options: ImportOptions,
    cancellation: &CancellationToken,
    mut progress: F,
) -> Result<PlannedImport>
where
    F: FnMut(TransferProgress),
{
    validate_import_options(options)?;
    let inspection = &reviewed.inspection;
    let current = fingerprint(&inspection.path)?;
    if current != inspection.fingerprint || current.len > options.max_file_bytes {
        return Err(invalid(
            "source",
            "the source changed since inspection or exceeds the import byte limit; inspect it again",
        ));
    }
    let mut report = ImportReport {
        inspection_id: inspection.inspection_id,
        status: ImportStatus::Aborted,
        source_rows: 0,
        accepted_rows: 0,
        rejected_rows: 0,
        quarantined_rows: 0,
        batches: 0,
        memory_bytes: 0,
        source_bytes: current.len,
        rejections: Vec::new(),
        rejection_details_truncated: false,
        failure: None,
        warnings: inspection.warnings.clone(),
    };
    let (projector, decode_schema, source_projection) = ImportProjector::compile(reviewed)?;
    let mut reader = SourceReader::open_configured(
        &inspection.path,
        inspection.format,
        decode_schema,
        options.batch_rows,
        inspection.options,
        source_projection.as_deref(),
        0,
    )?;
    let mut accepted_batches = Vec::new();

    'source: loop {
        if cancellation.is_cancelled() {
            report.status = ImportStatus::Cancelled;
            break;
        }
        let batch = match reader.next() {
            Ok(Some(batch)) => batch,
            Ok(None) => {
                report.status = ImportStatus::Ready;
                break;
            }
            Err(message) => {
                abort_import(&mut report, format!("source decoding failed: {message}"));
                break;
            }
        };
        if inspection.format == TransferFormat::ArrowIpc
            && let Err(error) = validate_batch_arrays(&batch)
        {
            abort_import(&mut report, format!("invalid Arrow input: {error}"));
            break;
        }
        let (projected, cell_errors) = match projector.project(&batch) {
            Ok(projected) => projected,
            Err(error) => {
                abort_import(&mut report, error.to_string());
                break;
            }
        };
        let projected_rows = projected.num_rows();
        if projected_rows == 0 {
            continue;
        }
        let projected_full_mem = if projected_rows > options.batch_rows {
            Some(projected.get_array_memory_size())
        } else {
            None
        };
        let mut offset = 0;
        while offset < projected_rows {
            if cancellation.is_cancelled() {
                report.status = ImportStatus::Cancelled;
                break 'source;
            }
            let take = (projected_rows - offset).min(options.batch_rows);
            let is_sliced = !(offset == 0 && take == projected_rows);
            let chunk = if is_sliced {
                projected.slice(offset, take)
            } else {
                projected.clone()
            };
            if report.source_rows + take as u64 > options.max_rows {
                report.status = ImportStatus::RowLimitReached;
                report.failure = Some(format!(
                    "import exceeds the {}-row limit; no append was planned",
                    options.max_rows
                ));
                break 'source;
            }
            let first_row = report.source_rows + 1;
            report.source_rows += take as u64;
            let mut log = RejectionLog {
                rejections: &mut report.rejections,
                rejected_rows: &mut report.rejected_rows,
                quarantined_rows: Some(&mut report.quarantined_rows),
                truncated: &mut report.rejection_details_truncated,
            };
            let validation = match validate_import_rows(
                &chunk,
                &reviewed.review.schema,
                &cell_errors,
                offset,
                first_row,
                reviewed.review.rejection_policy,
                options.rejection_detail_limit,
                &mut log,
            ) {
                Ok(valid) => valid,
                Err(error) => {
                    abort_import(&mut report, error.to_string());
                    break 'source;
                }
            };
            let Some(validation) = validation else {
                report.status = ImportStatus::Rejected;
                report.failure =
                    Some("a row violated the reviewed schema; no append was planned".to_owned());
                break 'source;
            };
            let was_all_valid = matches!(validation, BatchValidation::AllValid);
            let accepted = match filter_valid_rows(&chunk, validation, &reviewed.review.schema) {
                Ok(batch) => batch,
                Err(error) => {
                    abort_import(&mut report, error.to_string());
                    break 'source;
                }
            };
            if accepted.num_rows() > 0 {
                if accepted_batches.len() >= MAX_MUTATION_BATCHES {
                    abort_import(
                        &mut report,
                        format!("import exceeds the {MAX_MUTATION_BATCHES}-batch limit"),
                    );
                    break 'source;
                }
                let slice_parent = if is_sliced && was_all_valid {
                    projected_full_mem.map(|mem| (projected_rows, mem))
                } else {
                    None
                };
                let memory = logical_batch_memory_bytes(&accepted, slice_parent);
                if report.memory_bytes + memory as u64 > options.max_memory_bytes as u64 {
                    report.status = ImportStatus::MemoryLimitReached;
                    report.failure = Some(format!(
                        "accepted data exceeds the {}-byte memory limit; no append was planned",
                        options.max_memory_bytes
                    ));
                    break 'source;
                }
                report.accepted_rows += accepted.num_rows() as u64;
                report.memory_bytes += memory as u64;
                report.batches += 1;
                accepted_batches.push(accepted);
                progress(TransferProgress {
                    phase: TransferPhase::Import,
                    rows: report.accepted_rows,
                    bytes: report.memory_bytes,
                    batches: report.batches,
                });
            }
            offset += take;
        }
    }

    if fingerprint(&inspection.path)? != inspection.fingerprint {
        abort_import(
            &mut report,
            "the source changed while it was being read; inspect it again".to_owned(),
        );
    }
    if report.status == ImportStatus::Ready {
        if report.rejected_rows > 0 {
            report.quarantined_rows = report.rejected_rows;
            report.warnings.push(TransferWarning::new(
                "partial_import",
                format!(
                    "{} rows were quarantined; only the {} accepted rows are included in the append plan.",
                    report.rejected_rows, report.accepted_rows
                ),
            ));
        }
        if accepted_batches.is_empty() {
            report.status = ImportStatus::Rejected;
            report.failure = Some("the import contains no accepted rows".to_owned());
        } else {
            if report.rejected_rows > 0 {
                report.status = ImportStatus::ReadyWithRejections;
            }
            let intent = MutationIntent::append(reviewed.review.table.clone(), accepted_batches);
            progress(TransferProgress {
                phase: TransferPhase::Import,
                rows: report.accepted_rows,
                bytes: report.memory_bytes,
                batches: report.batches,
            });
            return Ok(PlannedImport {
                report,
                intent: Some(intent),
            });
        }
    }
    Ok(PlannedImport {
        report,
        intent: None,
    })
}

fn abort_import(report: &mut ImportReport, message: String) {
    if report.status != ImportStatus::Cancelled {
        report.status = ImportStatus::Aborted;
    }
    report.failure = Some(message);
}

fn decode_schema(reviewed: &ReviewedImport) -> Result<SchemaRef> {
    let target_by_source: HashMap<&str, &Field> = reviewed
        .review
        .mapping
        .iter()
        .filter_map(|mapping| {
            reviewed
                .review
                .schema
                .field_with_name(&mapping.target)
                .ok()
                .map(|field| (mapping.source.as_str(), field))
        })
        .collect();
    let fields = reviewed
        .inspection
        .source_schema
        .fields()
        .iter()
        .map(|source| {
            if let Some(target) = target_by_source.get(source.name().as_str()) {
                // CSV cells hold vectors and other nested values as JSON
                // text, which the projector parses row by row.
                if reviewed.inspection.format == TransferFormat::Csv
                    && is_nested(target.data_type())
                {
                    return Arc::new(Field::new(source.name(), DataType::Utf8, true));
                }
                Arc::new(
                    Field::new(source.name(), target.data_type().clone(), true)
                        .with_metadata(target.metadata().clone()),
                )
            } else {
                source.clone()
            }
        })
        .collect::<Vec<_>>();
    Ok(Arc::new(
        Schema::new(fields).with_metadata(reviewed.review.schema.metadata().clone()),
    ))
}

enum SourceColumnPlan {
    TopLevel(usize),
    NestedPath { root: usize, path: Vec<String> },
}

struct ColumnProjection {
    source: SourceColumnPlan,
    target_name: String,
    target_type: DataType,
    expected_vector_dim: Option<i32>,
}

/// Precompiled column projection, casting, and relaxed-schema plan executed
/// once per import instead of re-resolving names and rebuilding schemas on
/// every batch.
pub(super) struct ImportProjector {
    columns: Vec<ColumnProjection>,
    relaxed_schema: SchemaRef,
    /// Nested columns arrive as JSON text in CSV cells.
    csv: bool,
}

impl ImportProjector {
    /// Compiles a projector together with the full `decode_schema` and an
    /// optional sorted list of top-level source column indices for reader
    /// projection pushdown.
    pub(super) fn compile(
        reviewed: &ReviewedImport,
    ) -> Result<(Self, SchemaRef, Option<Vec<usize>>)> {
        let full_decode_schema = decode_schema(reviewed)?;
        let source_schema = &reviewed.inspection.source_schema;

        // Identify the minimal set of top-level source columns needed by mappings.
        let mut needed_indices = Vec::new();
        for mapping in &reviewed.review.mapping {
            let top_index = if let Ok(idx) = source_schema.index_of(&mapping.source) {
                idx
            } else {
                let root_name = mapping.source.split('.').next().ok_or_else(|| {
                    invalid(
                        "mapping",
                        format!("missing source column `{}`", mapping.source),
                    )
                })?;
                source_schema.index_of(root_name).map_err(|_| {
                    invalid(
                        "mapping",
                        format!("missing source column `{}`", mapping.source),
                    )
                })?
            };
            needed_indices.push(top_index);
        }
        needed_indices.sort_unstable();
        needed_indices.dedup();

        let can_push_projection = reviewed.inspection.format != TransferFormat::JsonLines
            && needed_indices.len() < source_schema.fields().len();

        let (source_projection, emitted_schema) = if can_push_projection {
            let projected = full_decode_schema
                .project(&needed_indices)
                .map_err(arrow_error("project import decode schema"))?;
            (Some(needed_indices), Arc::new(projected))
        } else {
            (None, full_decode_schema.clone())
        };

        let mapping_by_target: HashMap<&str, &ImportColumnMapping> = reviewed
            .review
            .mapping
            .iter()
            .map(|mapping| (mapping.target.as_str(), mapping))
            .collect();
        let mut columns = Vec::with_capacity(reviewed.review.schema.fields().len());
        for target in reviewed.review.schema.fields() {
            let mapping = mapping_by_target
                .get(target.name().as_str())
                .ok_or_else(|| {
                    invalid(
                        "mapping",
                        format!("missing mapping for target column `{}`", target.name()),
                    )
                })?;
            let source_plan = if let Ok(index) = emitted_schema.index_of(&mapping.source) {
                SourceColumnPlan::TopLevel(index)
            } else {
                let mut parts = mapping.source.split('.');
                let root_name = parts.next().ok_or_else(|| {
                    invalid(
                        "mapping",
                        format!("missing source column `{}`", mapping.source),
                    )
                })?;
                let root = emitted_schema.index_of(root_name).map_err(|_| {
                    invalid(
                        "mapping",
                        format!("missing source column `{}`", mapping.source),
                    )
                })?;
                let path = parts.map(str::to_owned).collect::<Vec<_>>();
                SourceColumnPlan::NestedPath { root, path }
            };
            let expected_vector_dim = match target.data_type() {
                DataType::FixedSizeList(_, expected) => Some(*expected),
                _ => None,
            };
            columns.push(ColumnProjection {
                source: source_plan,
                target_name: target.name().clone(),
                target_type: target.data_type().clone(),
                expected_vector_dim,
            });
        }

        // Nullability is checked row by row afterwards, so a null in a required
        // column is a per-row rejection rather than a batch construction failure.
        let relaxed_schema = Arc::new(Schema::new_with_metadata(
            reviewed
                .review
                .schema
                .fields()
                .iter()
                .map(|field| Arc::new(field.as_ref().clone().with_nullable(true)))
                .collect::<Vec<_>>(),
            reviewed.review.schema.metadata().clone(),
        ));

        Ok((
            Self {
                columns,
                relaxed_schema,
                csv: reviewed.inspection.format == TransferFormat::Csv,
            },
            full_decode_schema,
            source_projection,
        ))
    }

    /// The batch in the reviewed column order and types, with the CSV cells
    /// that could not be read as their column's type.
    pub(super) fn project(&self, batch: &RecordBatch) -> Result<(RecordBatch, CellErrors)> {
        let mut cell_errors = CellErrors::new();
        let mut columns: Vec<ArrayRef> = Vec::with_capacity(self.columns.len());
        for plan in &self.columns {
            let source = match &plan.source {
                SourceColumnPlan::TopLevel(index) => {
                    batch.columns().get(*index).cloned().ok_or_else(|| {
                        invalid("mapping", "source batch column index out of bounds")
                    })?
                }
                SourceColumnPlan::NestedPath { root, path } => {
                    let mut array =
                        batch.columns().get(*root).cloned().ok_or_else(|| {
                            invalid("mapping", "source struct index out of bounds")
                        })?;
                    for part in path {
                        let parent =
                            array
                                .as_any()
                                .downcast_ref::<StructArray>()
                                .ok_or_else(|| {
                                    invalid(
                                        "mapping",
                                        format!("expected struct column for `{part}`"),
                                    )
                                })?;
                        let child = parent
                            .column_by_name(part)
                            .ok_or_else(|| {
                                invalid("mapping", format!("missing nested source field `{part}`"))
                            })?
                            .clone();
                        if parent.null_count() == 0
                            || matches!(child.data_type(), DataType::Null | DataType::Union(_, _))
                        {
                            array = child;
                        } else {
                            let nulls = NullBuffer::union(parent.nulls(), child.nulls());
                            let data = child
                                .to_data()
                                .into_builder()
                                .nulls(nulls)
                                .build()
                                .map_err(arrow_error("extract nested import field"))?;
                            array = make_array(data);
                        }
                    }
                    array
                }
            };
            let array = if source.data_type() == &plan.target_type {
                source
            } else if self.csv && is_nested(&plan.target_type) {
                parse_cells(
                    &plan.target_name,
                    &source,
                    &plan.target_type,
                    &mut cell_errors,
                )?
            } else {
                arrow::compute::cast(&source, &plan.target_type)
                    .map_err(arrow_error("cast imported column"))?
            };
            if let Some(expected) = plan.expected_vector_dim
                && let DataType::FixedSizeList(_, actual) = array.data_type()
                && expected != *actual
            {
                return Err(LanceError::VectorDimension {
                    column: plan.target_name.clone(),
                    expected: usize::try_from(expected).unwrap_or(0),
                    actual: usize::try_from(*actual).unwrap_or(0),
                });
            }
            columns.push(array);
        }
        let projected = RecordBatch::try_new(self.relaxed_schema.clone(), columns)
            .map_err(arrow_error("construct projected import batch"))?;
        Ok((projected, cell_errors))
    }
}
