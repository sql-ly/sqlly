#![cfg(not(target_arch = "wasm32"))]

use std::collections::BTreeSet;

use arrow_array::cast::AsArray;
use arrow_array::types::{
    Int8Type, Int16Type, Int32Type, Int64Type, UInt8Type, UInt16Type, UInt32Type, UInt64Type,
};
use arrow_array::{Array, FixedSizeListArray, Float32Array};
use futures::TryStreamExt;
use serde::{Deserialize, Serialize};
use sqlly_lance::{
    CancellationToken, DataType, DistanceMetric, LanceAdapter, LanceError, RecordBatch, ScanRequest,
};
use thiserror::Error;

use crate::index_lab::{
    AnnSweepParameters, ExactScanBudget, FrontierPolicy, IndexLabConfiguration, IndexLabError,
    IndexLabRequest, LatencyPolicy, MAX_CONFIGURATIONS, MAX_QUERY_SET_SIZE, MAX_REPETITIONS,
    SeededQuerySet,
};

pub const MAX_SAMPLE_ROWS: usize = 100_000;
pub const MAX_SAMPLE_CANDIDATES: usize = 4_096;
pub const MAX_SAMPLE_ISSUES: usize = 64;
pub const MAX_SAMPLED_VECTOR_COMPONENTS: usize = 16 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum IndexLabQueryError {
    #[error("invalid index query sample input: {0}")]
    InvalidInput(String),
    #[error("invalid index query sample data: {0}")]
    InvalidData(String),
    #[error(transparent)]
    Lance(#[from] LanceError),
    #[error(transparent)]
    IndexLab(#[from] IndexLabError),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BenchmarkSampleRequest {
    pub table: String,
    pub version: u64,
    pub vector_column: String,
    pub id_column: String,
    pub dimensions: usize,
    pub row_budget: usize,
    pub candidate_budget: usize,
    pub query_budget: usize,
    pub seed: u64,
    pub offset: usize,
}

impl BenchmarkSampleRequest {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        table: impl Into<String>,
        version: u64,
        vector_column: impl Into<String>,
        id_column: impl Into<String>,
        dimensions: usize,
        row_budget: usize,
        candidate_budget: usize,
        query_budget: usize,
        seed: u64,
    ) -> Self {
        Self {
            table: table.into(),
            version,
            vector_column: vector_column.into(),
            id_column: id_column.into(),
            dimensions,
            row_budget,
            candidate_budget,
            query_budget,
            seed,
            offset: 0,
        }
    }

    fn validate(&self) -> Result<(), IndexLabQueryError> {
        for (name, value) in [
            ("table", &self.table),
            ("vector_column", &self.vector_column),
            ("id_column", &self.id_column),
        ] {
            if value.trim().is_empty() {
                return Err(IndexLabQueryError::InvalidInput(format!(
                    "{name} must not be empty"
                )));
            }
        }
        if self.vector_column == self.id_column {
            return Err(IndexLabQueryError::InvalidInput(
                "the vector and stable ID columns must be different".into(),
            ));
        }
        if self.version == 0 {
            return Err(IndexLabQueryError::InvalidInput(
                "a pinned dataset version starting at 1 is required".into(),
            ));
        }
        if self.dimensions == 0 {
            return Err(IndexLabQueryError::InvalidInput(
                "dimensions must be greater than zero".into(),
            ));
        }
        if self.row_budget == 0 || self.row_budget > MAX_SAMPLE_ROWS {
            return Err(IndexLabQueryError::InvalidInput(format!(
                "row_budget must be in 1..={MAX_SAMPLE_ROWS}"
            )));
        }
        if self.candidate_budget == 0 || self.candidate_budget > MAX_SAMPLE_CANDIDATES {
            return Err(IndexLabQueryError::InvalidInput(format!(
                "candidate_budget must be in 1..={MAX_SAMPLE_CANDIDATES}"
            )));
        }
        if self.query_budget == 0 || self.query_budget > MAX_QUERY_SET_SIZE {
            return Err(IndexLabQueryError::InvalidInput(format!(
                "query_budget must be in 1..={MAX_QUERY_SET_SIZE}"
            )));
        }
        if self.query_budget > self.candidate_budget || self.candidate_budget > self.row_budget {
            return Err(IndexLabQueryError::InvalidInput(
                "budgets must satisfy query_budget <= candidate_budget <= row_budget".into(),
            ));
        }
        let components = self
            .candidate_budget
            .checked_mul(self.dimensions)
            .ok_or_else(|| {
                IndexLabQueryError::InvalidInput("the sampled vector size overflows usize".into())
            })?;
        if components > MAX_SAMPLED_VECTOR_COMPONENTS {
            return Err(IndexLabQueryError::InvalidInput(format!(
                "candidate_budget times dimensions must not exceed {MAX_SAMPLED_VECTOR_COMPONENTS} Float32 components"
            )));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BenchmarkSampleIssueKind {
    NullVector,
    NullComponent,
    NonFiniteComponent,
    DimensionMismatch,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BenchmarkSampleIssue {
    pub row_offset: usize,
    pub stable_id: String,
    pub kind: BenchmarkSampleIssueKind,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BenchmarkQuerySample {
    pub table: String,
    pub requested_version: u64,
    pub resolved_version: u64,
    pub vector_column: String,
    pub id_column: String,
    pub dimensions: usize,
    pub offset: usize,
    pub rows_examined: usize,
    pub rejected_rows: usize,
    pub issues: Vec<BenchmarkSampleIssue>,
    pub issues_truncated: bool,
    pub row_budget_reached: bool,
    pub candidate_budget_reached: bool,
    pub candidates: Vec<crate::index_lab::BenchmarkQuery>,
    pub query_set: SeededQuerySet,
    pub caveats: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexLabQueryRequest {
    pub sample: BenchmarkSampleRequest,
    pub filter: Option<String>,
    pub prefilter: bool,
    pub k: usize,
    pub metric: DistanceMetric,
    pub exact_scan_budget: ExactScanBudget,
    pub configurations: Vec<IndexLabConfiguration>,
    pub repetitions: usize,
    pub latency_policy: LatencyPolicy,
    pub frontier_policy: FrontierPolicy,
}

impl IndexLabQueryRequest {
    pub fn new(sample: BenchmarkSampleRequest) -> Self {
        let exact_scans = sample.query_budget * 3;
        Self {
            sample,
            filter: None,
            prefilter: true,
            k: 10,
            metric: DistanceMetric::L2,
            exact_scan_budget: ExactScanBudget {
                max_scans: exact_scans,
            },
            configurations: vec![
                IndexLabConfiguration::exact(),
                IndexLabConfiguration::current_ann(),
            ],
            repetitions: 3,
            latency_policy: LatencyPolicy::default(),
            frontier_policy: FrontierPolicy::default(),
        }
    }

    pub fn exact_only(mut self) -> Self {
        self.configurations = vec![IndexLabConfiguration::exact()];
        self
    }

    pub fn with_ann_parameters(mut self, ann: AnnSweepParameters) -> Self {
        if self.configurations.len() == 1
            && self.configurations[0].mode == crate::index_lab::IndexLabMode::Exact
        {
            self.configurations
                .push(IndexLabConfiguration::current_ann());
        }
        for configuration in &mut self.configurations {
            if configuration.mode == crate::index_lab::IndexLabMode::Approximate {
                configuration.ann = ann;
            }
        }
        self
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreparedIndexLab {
    pub sample: BenchmarkQuerySample,
    pub request: IndexLabRequest,
}

pub async fn sample_benchmark_queries(
    adapter: &LanceAdapter,
    request: &BenchmarkSampleRequest,
    cancellation: CancellationToken,
) -> Result<BenchmarkQuerySample, IndexLabQueryError> {
    request.validate()?;
    if cancellation.is_cancelled() {
        return Err(LanceError::Cancelled.into());
    }
    let schema = adapter
        .schema(&request.table, Some(request.version), &cancellation)
        .await?;
    if schema.resolved_version != request.version {
        return Err(IndexLabQueryError::InvalidData(format!(
            "requested version {} resolved to {}",
            request.version, schema.resolved_version
        )));
    }
    validate_id_field(
        schema
            .arrow_schema
            .field_with_name(&request.id_column)
            .map_err(|_| {
                IndexLabQueryError::InvalidInput(format!(
                    "unknown stable ID column `{}`",
                    request.id_column
                ))
            })?
            .data_type(),
    )?;
    let vector_field = schema
        .arrow_schema
        .field_with_name(&request.vector_column)
        .map_err(|_| {
            IndexLabQueryError::InvalidInput(format!(
                "unknown vector column `{}`",
                request.vector_column
            ))
        })?;
    let DataType::FixedSizeList(element, dimensions) = vector_field.data_type() else {
        return Err(IndexLabQueryError::InvalidInput(
            "the selected vector column must be a fixed-size Float32 list".into(),
        ));
    };
    if element.data_type() != &DataType::Float32 {
        return Err(IndexLabQueryError::InvalidInput(format!(
            "the selected vector column contains {}, not Float32",
            element.data_type()
        )));
    }
    let actual_dimensions = usize::try_from(*dimensions).map_err(|_| {
        IndexLabQueryError::InvalidInput("the vector column has negative dimensions".into())
    })?;
    if actual_dimensions != request.dimensions {
        return Err(IndexLabQueryError::InvalidInput(format!(
            "vector dimensions are {actual_dimensions}, not the requested {}",
            request.dimensions
        )));
    }

    let scan = adapter
        .scan(
            ScanRequest {
                table: request.table.clone(),
                version: Some(request.version),
                projection: vec![request.id_column.clone(), request.vector_column.clone()],
                limit: request.row_budget,
                offset: request.offset,
            },
            cancellation.clone(),
        )
        .await?;
    validate_scan_provenance(&scan.provenance, request)?;
    let mut stream = scan.stream;
    let mut candidates = Vec::with_capacity(request.candidate_budget);
    let mut seen_ids = BTreeSet::new();
    let mut issues = Vec::new();
    let mut rows_examined = 0_usize;
    let mut rejected_rows = 0_usize;
    let mut issues_truncated = false;

    'scan: while let Some(batch) = stream.try_next().await? {
        if cancellation.is_cancelled() {
            return Err(LanceError::Cancelled.into());
        }
        let id_column = required_column(&batch, &request.id_column)?;
        let vector_column = required_column(&batch, &request.vector_column)?;
        for row in 0..batch.num_rows() {
            if cancellation.is_cancelled() {
                return Err(LanceError::Cancelled.into());
            }
            if rows_examined >= request.row_budget {
                return Err(IndexLabQueryError::InvalidData(
                    "the engine returned more rows than the sample row budget".into(),
                ));
            }
            let row_offset = request.offset.checked_add(rows_examined).ok_or_else(|| {
                IndexLabQueryError::InvalidData("the sample row offset overflows usize".into())
            })?;
            rows_examined += 1;
            let stable_id = stable_id(id_column.as_ref(), row).map_err(|reason| {
                IndexLabQueryError::InvalidData(format!("row {row_offset}: {reason}"))
            })?;
            if !seen_ids.insert(stable_id.clone()) {
                return Err(IndexLabQueryError::InvalidData(format!(
                    "duplicate stable ID `{stable_id}` at row {row_offset}"
                )));
            }
            match stored_vector(vector_column.as_ref(), row, request.dimensions) {
                Ok(vector) => {
                    candidates.push(crate::index_lab::BenchmarkQuery::new(stable_id, vector));
                    if candidates.len() == request.candidate_budget {
                        break 'scan;
                    }
                }
                Err(kind) => {
                    rejected_rows += 1;
                    if issues.len() < MAX_SAMPLE_ISSUES {
                        issues.push(BenchmarkSampleIssue {
                            row_offset,
                            stable_id,
                            kind,
                        });
                    } else {
                        issues_truncated = true;
                    }
                }
            }
        }
    }
    if cancellation.is_cancelled() {
        return Err(LanceError::Cancelled.into());
    }
    if candidates.is_empty() {
        return Err(IndexLabQueryError::InvalidData(format!(
            "none of the {rows_examined} examined rows contained a usable Float32 vector"
        )));
    }

    let row_budget_reached = rows_examined == request.row_budget;
    let candidate_budget_reached = candidates.len() == request.candidate_budget;
    let query_set =
        SeededQuerySet::from_candidate_slice(&candidates, request.seed, request.query_budget)?;
    let mut caveats = vec![format!(
        "Candidates come from up to {} consecutive rows beginning at offset {}; this is not corpus-wide random sampling.",
        request.row_budget, request.offset
    )];
    if candidate_budget_reached {
        caveats.push(
            "The candidate budget stopped the scan; later rows were not examined and the sample is not corpus-wide."
                .into(),
        );
    } else if row_budget_reached {
        caveats.push(
            "The row budget was reached; rows after the bounded page may not have been examined."
                .into(),
        );
    }
    if rejected_rows != 0 {
        caveats.push(format!(
            "{rejected_rows} rows were excluded because their stored vectors were null, incomplete, non-finite, or had unexpected dimensions."
        ));
    }
    if issues_truncated {
        caveats.push(format!(
            "Only the first {MAX_SAMPLE_ISSUES} rejected-row issues are retained; rejected_rows is the complete count within the examined page."
        ));
    }
    if query_set.queries.len() < request.query_budget {
        caveats.push(format!(
            "Only {} valid candidates were available for the requested {} seeded queries.",
            candidates.len(),
            request.query_budget
        ));
    }

    Ok(BenchmarkQuerySample {
        table: request.table.clone(),
        requested_version: request.version,
        resolved_version: schema.resolved_version,
        vector_column: request.vector_column.clone(),
        id_column: request.id_column.clone(),
        dimensions: request.dimensions,
        offset: request.offset,
        rows_examined,
        rejected_rows,
        issues,
        issues_truncated,
        row_budget_reached,
        candidate_budget_reached,
        candidates,
        query_set,
        caveats,
    })
}

pub async fn prepare_index_lab(
    adapter: &LanceAdapter,
    request: &IndexLabQueryRequest,
    cancellation: CancellationToken,
) -> Result<PreparedIndexLab, IndexLabQueryError> {
    validate_benchmark_options(request)?;
    let sample = sample_benchmark_queries(adapter, &request.sample, cancellation).await?;
    let mut prepared = IndexLabRequest::new(
        request.sample.table.clone(),
        request.sample.vector_column.clone(),
        request.sample.id_column.clone(),
        sample.query_set.clone(),
    );
    prepared.version = Some(request.sample.version);
    prepared.filter = request.filter.clone();
    prepared.prefilter = request.prefilter;
    prepared.k = request.k;
    prepared.metric = request.metric;
    prepared.exact_scan_budget = request.exact_scan_budget;
    prepared.configurations = request.configurations.clone();
    prepared.repetitions = request.repetitions;
    prepared.latency_policy = request.latency_policy;
    prepared.frontier_policy = request.frontier_policy;
    Ok(PreparedIndexLab {
        sample,
        request: prepared,
    })
}

fn validate_benchmark_options(request: &IndexLabQueryRequest) -> Result<(), IndexLabQueryError> {
    if request.k == 0 || request.k > sqlly_lance::MAX_SEARCH_K {
        return Err(IndexLabQueryError::InvalidInput(format!(
            "K must be in 1..={}",
            sqlly_lance::MAX_SEARCH_K
        )));
    }
    if request
        .filter
        .as_ref()
        .is_some_and(|filter| filter.trim().is_empty())
    {
        return Err(IndexLabQueryError::InvalidInput(
            "filter must be nonempty when supplied".into(),
        ));
    }
    if request.repetitions == 0 || request.repetitions > MAX_REPETITIONS {
        return Err(IndexLabQueryError::InvalidInput(format!(
            "repetitions must be in 1..={MAX_REPETITIONS}"
        )));
    }
    if request.configurations.is_empty() || request.configurations.len() > MAX_CONFIGURATIONS {
        return Err(IndexLabQueryError::InvalidInput(format!(
            "configurations must contain 1..={MAX_CONFIGURATIONS} entries"
        )));
    }
    Ok(())
}

fn validate_id_field(data_type: &DataType) -> Result<(), IndexLabQueryError> {
    if matches!(
        data_type,
        DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::UInt64
            | DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
    ) {
        Ok(())
    } else {
        Err(IndexLabQueryError::InvalidInput(format!(
            "stable IDs must be integers or strings, not {data_type}"
        )))
    }
}

fn stable_id(array: &dyn Array, row: usize) -> Result<String, String> {
    if array.is_null(row) {
        return Err("the stable ID is null".into());
    }
    let id = match array.data_type() {
        DataType::Int8 => array.as_primitive::<Int8Type>().value(row).to_string(),
        DataType::Int16 => array.as_primitive::<Int16Type>().value(row).to_string(),
        DataType::Int32 => array.as_primitive::<Int32Type>().value(row).to_string(),
        DataType::Int64 => array.as_primitive::<Int64Type>().value(row).to_string(),
        DataType::UInt8 => array.as_primitive::<UInt8Type>().value(row).to_string(),
        DataType::UInt16 => array.as_primitive::<UInt16Type>().value(row).to_string(),
        DataType::UInt32 => array.as_primitive::<UInt32Type>().value(row).to_string(),
        DataType::UInt64 => array.as_primitive::<UInt64Type>().value(row).to_string(),
        DataType::Utf8 => array.as_string::<i32>().value(row).to_owned(),
        DataType::LargeUtf8 => array.as_string::<i64>().value(row).to_owned(),
        DataType::Utf8View => array.as_string_view().value(row).to_owned(),
        other => return Err(format!("unsupported stable ID type {other}")),
    };
    if id.trim().is_empty() {
        Err("the stable ID is empty".into())
    } else {
        Ok(id)
    }
}

fn stored_vector(
    array: &dyn Array,
    row: usize,
    dimensions: usize,
) -> Result<Vec<f32>, BenchmarkSampleIssueKind> {
    let list = array
        .as_any()
        .downcast_ref::<FixedSizeListArray>()
        .expect("the schema was validated as a fixed-size list");
    if list.is_null(row) {
        return Err(BenchmarkSampleIssueKind::NullVector);
    }
    let values = list.value(row);
    let values = values
        .as_any()
        .downcast_ref::<Float32Array>()
        .expect("the schema was validated as Float32");
    if values.len() != dimensions {
        return Err(BenchmarkSampleIssueKind::DimensionMismatch);
    }
    let mut vector = Vec::with_capacity(dimensions);
    for index in 0..values.len() {
        if values.is_null(index) {
            return Err(BenchmarkSampleIssueKind::NullComponent);
        }
        let value = values.value(index);
        if !value.is_finite() {
            return Err(BenchmarkSampleIssueKind::NonFiniteComponent);
        }
        vector.push(value);
    }
    Ok(vector)
}

fn required_column(
    batch: &RecordBatch,
    name: &str,
) -> Result<arrow_array::ArrayRef, IndexLabQueryError> {
    batch.column_by_name(name).cloned().ok_or_else(|| {
        IndexLabQueryError::InvalidData(format!(
            "the scan result does not contain requested column `{name}`"
        ))
    })
}

fn validate_scan_provenance(
    provenance: &sqlly_lance::RunProvenance,
    request: &BenchmarkSampleRequest,
) -> Result<(), IndexLabQueryError> {
    if provenance.tables.len() != 1 {
        return Err(IndexLabQueryError::InvalidData(
            "the sample scan has ambiguous table provenance".into(),
        ));
    }
    let table = &provenance.tables[0];
    if table.table != request.table || table.version != request.version {
        return Err(IndexLabQueryError::InvalidData(
            "the sample scan used a different table or version".into(),
        ));
    }
    Ok(())
}
