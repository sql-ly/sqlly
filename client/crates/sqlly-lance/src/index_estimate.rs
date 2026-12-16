//! Create-index build estimates measured on a real sample (spec IDX).
//!
//! An estimate exists only when an index was actually built on a sample of the table's rows in
//! a scratch directory and timed. Scaling the measured time to the whole table is a linear
//! extrapolation and is labeled as such; when no measurement is possible the result says why
//! instead of guessing.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use futures::TryStreamExt;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::LanceAdapter;
use crate::ddl::{IndexBuildSpec, build_lancedb_index, validate_index_spec};
use crate::error::{LanceError, Result};
use crate::model::ScanRequest;
use crate::stream::cancellable;

pub const DEFAULT_ESTIMATE_SAMPLE_ROWS: usize = 5_000;
pub const MAX_ESTIMATE_SAMPLE_ROWS: usize = 50_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexBuildEstimateRequest {
    pub table: String,
    pub column: String,
    pub spec: IndexBuildSpec,
    pub sample_rows: usize,
    /// An existing directory outside the dataset. A temporary sample table is created inside
    /// it and removed afterwards.
    pub scratch_dir: PathBuf,
}

impl IndexBuildEstimateRequest {
    pub fn new(
        table: impl Into<String>,
        column: impl Into<String>,
        spec: IndexBuildSpec,
        scratch_dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            table: table.into(),
            column: column.into(),
            spec,
            sample_rows: DEFAULT_ESTIMATE_SAMPLE_ROWS,
            scratch_dir: scratch_dir.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EstimateMethod {
    /// The sample was the whole table, so the time is a direct measurement.
    MeasuredWholeTable,
    /// Sample time scaled by row count. Index training is not linear in rows, so treat the
    /// result as a rough order of magnitude.
    LinearExtrapolationFromSample,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EstimateUnavailable {
    EmptyTable,
    /// IVF training needs at least one sample row per partition.
    SampleTooSmall {
        sample_rows: u64,
        required_rows: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexBuildEstimate {
    Measured {
        sample_rows: u64,
        total_rows: u64,
        measured: Duration,
        estimated_total: Duration,
        method: EstimateMethod,
    },
    Unavailable(EstimateUnavailable),
}

impl LanceAdapter {
    /// Builds the requested index on a sample copy in `scratch_dir` and times it.
    ///
    /// The source table is only read. Cancellation stops the sample build; the scratch table is
    /// removed on every path that returns.
    pub async fn estimate_index_build(
        &self,
        request: IndexBuildEstimateRequest,
        cancellation: &CancellationToken,
    ) -> Result<IndexBuildEstimate> {
        validate_index_spec(&request.spec)?;
        if request.sample_rows == 0 || request.sample_rows > MAX_ESTIMATE_SAMPLE_ROWS {
            return Err(LanceError::invalid_input(
                "sample_rows",
                format!("sample rows must be in 1..={MAX_ESTIMATE_SAMPLE_ROWS}"),
            ));
        }
        let scratch =
            validate_scratch(request.scratch_dir.clone(), self.info().path.clone()).await?;
        let total_rows = self.head_row_count(&request.table, cancellation).await?;
        if total_rows == 0 {
            return Ok(IndexBuildEstimate::Unavailable(
                EstimateUnavailable::EmptyTable,
            ));
        }
        let mut scan = ScanRequest::new(&request.table);
        scan.projection = vec![request.column.clone()];
        scan.limit = request.sample_rows;
        let result = self.scan(scan, cancellation.clone()).await?;
        let batches = result.stream.try_collect::<Vec<_>>().await?;
        let sample_rows = batches
            .iter()
            .map(|batch| batch.num_rows() as u64)
            .sum::<u64>();
        if sample_rows == 0 {
            return Ok(IndexBuildEstimate::Unavailable(
                EstimateUnavailable::EmptyTable,
            ));
        }
        if let IndexBuildSpec::IvfFlat { num_partitions, .. } = request.spec
            && sample_rows < u64::from(num_partitions)
        {
            return Ok(IndexBuildEstimate::Unavailable(
                EstimateUnavailable::SampleTooSmall {
                    sample_rows,
                    required_rows: u64::from(num_partitions),
                },
            ));
        }
        let workdir = ScratchDirGuard::new(scratch.join(format!(
            "sqlly-index-estimate-{}",
            crate::mutation::next_operation_id()
        )));
        let measured = measure(workdir.path(), batches, &request, cancellation).await;
        workdir.cleanup().await;
        let measured = measured?;
        let (estimated_total, method) = if sample_rows >= total_rows {
            (measured, EstimateMethod::MeasuredWholeTable)
        } else {
            let scale = total_rows as f64 / sample_rows as f64;
            (
                scale_duration(measured, scale),
                EstimateMethod::LinearExtrapolationFromSample,
            )
        };
        Ok(IndexBuildEstimate::Measured {
            sample_rows,
            total_rows,
            measured,
            estimated_total,
            method,
        })
    }

    async fn head_row_count(&self, table: &str, cancellation: &CancellationToken) -> Result<u64> {
        let dataset = self.head_dataset(table, cancellation).await?;
        let rows = cancellable(
            async {
                dataset
                    .count_rows(None)
                    .await
                    .map_err(LanceError::lance("count rows for index estimate"))
            },
            cancellation,
        )
        .await?;
        Ok(rows as u64)
    }
}

async fn measure(
    workdir: &Path,
    batches: Vec<arrow_array::RecordBatch>,
    request: &IndexBuildEstimateRequest,
    cancellation: &CancellationToken,
) -> Result<Duration> {
    let uri = crate::path::sdk_path(workdir).ok_or_else(|| LanceError::InvalidPath {
        path: workdir.to_path_buf(),
        reason: "scratch paths must be valid UTF-8 for the Lance SDK".to_owned(),
    })?;
    let schema = batches
        .first()
        .map(arrow_array::RecordBatch::schema)
        .ok_or_else(|| LanceError::invalid_input("sample_rows", "the sample is empty"))?;
    let index = build_lancedb_index(&request.spec)?;
    let column = request.column.clone();
    cancellable(
        async move {
            let connection = lancedb::connect(&uri)
                .execute()
                .await
                .map_err(LanceError::lancedb("open scratch database"))?;
            let reader = arrow_array::RecordBatchIterator::new(batches.into_iter().map(Ok), schema);
            let table = connection
                .create_table(
                    "sample",
                    Box::new(reader) as Box<dyn arrow_array::RecordBatchReader + Send>,
                )
                .execute()
                .await
                .map_err(LanceError::lancedb("write index estimate sample"))?;
            let started = Instant::now();
            table
                .create_index(&[column.as_str()], index)
                .execute()
                .await
                .map_err(LanceError::lancedb("build sample index"))?;
            Ok(started.elapsed())
        },
        cancellation,
    )
    .await
}

struct ScratchDirGuard {
    path: Option<PathBuf>,
}

impl ScratchDirGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn path(&self) -> &Path {
        self.path
            .as_deref()
            .expect("scratch path stays populated until cleanup or drop")
    }

    async fn cleanup(mut self) {
        if let Some(path) = self.path.take() {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = std::fs::remove_dir_all(path);
            })
            .await;
        }
    }
}

impl Drop for ScratchDirGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

fn scale_duration(measured: Duration, scale: f64) -> Duration {
    Duration::try_from_secs_f64((measured.as_secs_f64() * scale).min(Duration::MAX.as_secs_f64()))
        .unwrap_or(Duration::MAX)
}

async fn validate_scratch(scratch: PathBuf, source: PathBuf) -> Result<PathBuf> {
    let fallback_path = scratch.clone();
    tokio::task::spawn_blocking(move || validate_scratch_sync(&scratch, &source))
        .await
        .map_err(|error| LanceError::InvalidPath {
            path: fallback_path,
            reason: format!("validate scratch directory task failed: {error}"),
        })?
}

fn validate_scratch_sync(scratch: &Path, source: &Path) -> Result<PathBuf> {
    let invalid = |reason: &str| LanceError::InvalidPath {
        path: scratch.to_path_buf(),
        reason: reason.to_owned(),
    };
    if !scratch.is_absolute() {
        return Err(invalid("the scratch directory must be an absolute path"));
    }
    let canonical =
        std::fs::canonicalize(scratch).map_err(|_| invalid("the scratch directory must exist"))?;
    if !canonical.is_dir() {
        return Err(invalid("the scratch path must be a directory"));
    }
    let canonical_source = std::fs::canonicalize(source).unwrap_or_else(|_| source.to_path_buf());
    if canonical.starts_with(&canonical_source) {
        return Err(invalid(
            "the scratch directory must be outside the dataset being measured",
        ));
    }
    Ok(canonical)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scale_duration_never_panics_on_overflow_or_infinity() {
        assert_eq!(scale_duration(Duration::MAX, 10.0), Duration::MAX);
        assert_eq!(
            scale_duration(Duration::from_secs(1), f64::INFINITY),
            Duration::MAX
        );
        assert_eq!(
            scale_duration(Duration::from_secs(1), f64::NAN),
            Duration::MAX
        );
        assert_eq!(
            scale_duration(Duration::from_millis(500), 4.0),
            Duration::from_secs(2)
        );
    }

    #[test]
    fn scratch_guard_cleans_up_on_drop() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("estimate-workdir");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("marker"), b"ok").unwrap();
        {
            let _guard = ScratchDirGuard::new(target.clone());
            assert!(target.exists());
        }
        assert!(!target.exists());
    }

    #[test]
    fn validate_scratch_rejects_overlap_after_canonicalizing_source() {
        let root = tempfile::tempdir().unwrap();
        let dataset = root.path().join("dataset.lance");
        let nested = dataset.join("scratch");
        std::fs::create_dir_all(&nested).unwrap();
        assert!(validate_scratch_sync(&nested, &dataset).is_err());
        assert!(validate_scratch_sync(&dataset, &dataset).is_err());
        let outside = root.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        assert!(validate_scratch_sync(&outside, &dataset).is_ok());
    }
}
