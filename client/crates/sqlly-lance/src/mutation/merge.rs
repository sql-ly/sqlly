//! Keyed upsert through Lance merge-insert (spec DATA).
//!
//! Lance does not enforce key uniqueness. The preview therefore counts key matches itself,
//! rejects keys that match several target rows, and applies the caller's explicit duplicate
//! and null-key policies before anything is staged. Commit stages the merge, checks the
//! engine's counts against the preview, and only then commits without retries.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use arrow::row::{RowConverter, SortField};
use arrow_array::{Array, RecordBatch};
use arrow_schema::Schema as ArrowSchema;
use futures::TryStreamExt;
use lance::Dataset;
use lance::dataset::{
    CommitBuilder, MergeInsertBuilder, SourceDedupeBehavior, WhenMatched, WhenNotMatched,
};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::{
    MutationOutcome, MutationSamples, MutationWarning, PreviewData, bounded_batches, ensure_head,
    validate_append,
};
use crate::error::{LanceError, Result};
use crate::stream::cancellable;

pub const MAX_MERGE_KEY_COLUMNS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeMatched {
    /// Replace each matched target row with its source row.
    UpdateAll,
    /// Keep matched target rows unchanged.
    DoNothing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeNotMatched {
    InsertAll,
    DoNothing,
}

/// What to do when the source repeats a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DuplicateKeyPolicy {
    Reject,
    /// Keep the first source row for each key and skip later ones.
    KeepFirst,
}

/// What to do with source rows whose key contains null. Null never equals null, so such rows
/// never match an existing row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NullKeyPolicy {
    Reject,
    /// Treat them as unmatched: inserted with `InsertAll`, skipped with `DoNothing`.
    TreatAsUnmatched,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeOptions {
    pub key_columns: Vec<String>,
    pub when_matched: MergeMatched,
    pub when_not_matched: MergeNotMatched,
    pub duplicate_keys: DuplicateKeyPolicy,
    pub null_keys: NullKeyPolicy,
}

impl MergeOptions {
    /// Update matched rows and insert new ones, rejecting duplicate or null source keys.
    pub fn upsert(key_columns: Vec<String>) -> Self {
        Self {
            key_columns,
            when_matched: MergeMatched::UpdateAll,
            when_not_matched: MergeNotMatched::InsertAll,
            duplicate_keys: DuplicateKeyPolicy::Reject,
            null_keys: NullKeyPolicy::Reject,
        }
    }
}

/// Exact counts computed against the observed head.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergePreviewCounts {
    pub source_rows: u64,
    pub null_key_source_rows: u64,
    /// Source rows that repeat an earlier key (skipped under `KeepFirst`).
    pub duplicate_source_rows: u64,
    pub matched_keys: u64,
    pub unmatched_source_rows: u64,
    pub expected_updates: u64,
    pub expected_inserts: u64,
}

pub(super) fn validate_shape(batches: &[RecordBatch], options: &MergeOptions) -> Result<()> {
    if options.key_columns.is_empty() || options.key_columns.len() > MAX_MERGE_KEY_COLUMNS {
        return Err(LanceError::invalid_input(
            "key_columns",
            format!("merge requires 1..={MAX_MERGE_KEY_COLUMNS} key columns"),
        ));
    }
    let mut seen = BTreeSet::new();
    for key in &options.key_columns {
        if key.trim().is_empty() || !seen.insert(key.as_str()) {
            return Err(LanceError::invalid_input(
                "key_columns",
                "key columns must be nonempty and listed once",
            ));
        }
    }
    if options.when_matched == MergeMatched::DoNothing
        && options.when_not_matched == MergeNotMatched::DoNothing
    {
        return Err(LanceError::invalid_input(
            "options",
            "a merge that neither updates nor inserts would change nothing",
        ));
    }
    super::append_row_count(batches)?;
    Ok(())
}

pub(super) async fn preview(
    dataset: &Dataset,
    table: &str,
    batches: &[RecordBatch],
    options: &MergeOptions,
    sample_limit: usize,
    cancellation: &CancellationToken,
) -> Result<PreviewData> {
    let counts = count(dataset, table, batches, options, cancellation).await?;
    let mut warnings = vec![MutationWarning::UniquenessNotEnforced {
        key_columns: options.key_columns.clone(),
    }];
    if counts.duplicate_source_rows != 0 {
        warnings.push(MutationWarning::SourceDuplicatesSkipped {
            rows: counts.duplicate_source_rows,
        });
    }
    let affected_rows = counts.expected_updates + counts.expected_inserts;
    let after = bounded_batches(batches, sample_limit);
    Ok(PreviewData {
        affected_rows,
        samples: MutationSamples {
            before: Vec::new(),
            after,
            truncated: counts.source_rows > sample_limit as u64,
        },
        warnings,
        merge_counts: Some(counts),
    })
}

pub(super) async fn execute(
    dataset: &Dataset,
    table: &str,
    batches: &[RecordBatch],
    options: &MergeOptions,
    observed_head_version: u64,
    previewed_expected: Option<(u64, u64)>,
    cancellation: &CancellationToken,
) -> Result<(Dataset, u64, MutationOutcome)> {
    ensure_head(dataset, observed_head_version, cancellation).await?;
    let (expected_updates, expected_inserts) = match previewed_expected {
        Some(expected) => expected,
        None => {
            let expected = count(dataset, table, batches, options, cancellation).await?;
            ensure_head(dataset, observed_head_version, cancellation).await?;
            (expected.expected_updates, expected.expected_inserts)
        }
    };
    let source = Arc::new(dataset.clone());
    let mut builder = MergeInsertBuilder::try_new(source.clone(), options.key_columns.clone())
        .map_err(LanceError::lance("configure merge"))?;
    builder
        .when_matched(match options.when_matched {
            MergeMatched::UpdateAll => WhenMatched::UpdateAll,
            MergeMatched::DoNothing => WhenMatched::DoNothing,
        })
        .when_not_matched(match options.when_not_matched {
            MergeNotMatched::InsertAll => WhenNotMatched::InsertAll,
            MergeNotMatched::DoNothing => WhenNotMatched::DoNothing,
        })
        .source_dedupe_behavior(match options.duplicate_keys {
            DuplicateKeyPolicy::Reject => SourceDedupeBehavior::Fail,
            DuplicateKeyPolicy::KeepFirst => SourceDedupeBehavior::FirstSeen,
        })
        .conflict_retries(0);
    let job = builder
        .try_build()
        .map_err(LanceError::lance("plan merge"))?;
    let staged = cancellable(
        async {
            job.execute_uncommitted_batches(batches.to_vec())
                .await
                .map_err(LanceError::lance("stage merge"))
        },
        cancellation,
    )
    .await?;
    if staged.stats.num_updated_rows != expected_updates
        || staged.stats.num_inserted_rows != expected_inserts
    {
        return Err(LanceError::invalid_input(
            "batches",
            format!(
                "the engine staged {} updates and {} inserts but the preview expected {} and {}; nothing was committed",
                staged.stats.num_updated_rows,
                staged.stats.num_inserted_rows,
                expected_updates,
                expected_inserts
            ),
        ));
    }
    ensure_head(dataset, observed_head_version, cancellation).await?;
    let mut commit = CommitBuilder::new(source).with_max_retries(0);
    if let Some(affected_rows) = staged.affected_rows {
        commit = commit.with_affected_rows(affected_rows);
    }
    let committed = cancellable(
        async {
            commit
                .execute(staged.transaction)
                .await
                .map_err(LanceError::lance("commit merge"))
        },
        cancellation,
    )
    .await?;
    Ok((
        committed,
        expected_updates + expected_inserts,
        MutationOutcome::Committed,
    ))
}

async fn count(
    dataset: &Dataset,
    table: &str,
    batches: &[RecordBatch],
    options: &MergeOptions,
    cancellation: &CancellationToken,
) -> Result<MergePreviewCounts> {
    let schema = ArrowSchema::from(dataset.schema());
    validate_append(&schema, batches)?;
    let key_indices = options
        .key_columns
        .iter()
        .map(|key| {
            schema.index_of(key).map_err(|_| LanceError::UnknownColumn {
                table: table.to_owned(),
                column: key.clone(),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let fields = key_indices
        .iter()
        .map(|index| SortField::new(schema.field(*index).data_type().clone()))
        .collect::<Vec<_>>();
    let converter = RowConverter::new(fields).map_err(LanceError::arrow("prepare merge keys"))?;

    let mut counts = MergePreviewCounts::default();
    let mut source_keys: HashMap<Box<[u8]>, u64> = HashMap::new();
    for batch in batches {
        let columns = key_indices
            .iter()
            .map(|index| batch.column(*index).clone())
            .collect::<Vec<_>>();
        let rows = converter
            .convert_columns(&columns)
            .map_err(LanceError::arrow("encode source merge keys"))?;
        for row in 0..batch.num_rows() {
            counts.source_rows += 1;
            if columns.iter().any(|column| column.is_null(row)) {
                counts.null_key_source_rows += 1;
                continue;
            }
            let key = rows.row(row).data();
            if source_keys.contains_key(key) {
                counts.duplicate_source_rows += 1;
            } else {
                source_keys.insert(Box::from(key), 0);
            }
        }
    }
    if counts.null_key_source_rows != 0 && options.null_keys == NullKeyPolicy::Reject {
        return Err(LanceError::invalid_input(
            "batches",
            format!(
                "{} source rows have a null key; choose the treat-as-unmatched policy or fix the source",
                counts.null_key_source_rows
            ),
        ));
    }
    if counts.duplicate_source_rows != 0 && options.duplicate_keys == DuplicateKeyPolicy::Reject {
        return Err(LanceError::invalid_input(
            "batches",
            format!(
                "{} source rows repeat an earlier key; choose the keep-first policy or fix the source",
                counts.duplicate_source_rows
            ),
        ));
    }

    let mut scanner = dataset.scan();
    scanner
        .project(&options.key_columns)
        .map_err(LanceError::lance("project merge keys"))?;
    let mut stream = cancellable(
        async {
            scanner
                .try_into_stream()
                .await
                .map_err(LanceError::lance("scan merge targets"))
        },
        cancellation,
    )
    .await?
    .map_err(LanceError::lance("read merge targets"));
    while let Some(batch) = cancellable(stream.try_next(), cancellation).await? {
        let rows = converter
            .convert_columns(batch.columns())
            .map_err(LanceError::arrow("encode target merge keys"))?;
        for row in 0..batch.num_rows() {
            if batch.columns().iter().any(|column| column.is_null(row)) {
                continue;
            }
            if let Some(matches) = source_keys.get_mut(rows.row(row).data()) {
                *matches += 1;
            }
        }
    }
    let repeated = source_keys.values().filter(|count| **count > 1).count();
    if repeated != 0 {
        return Err(LanceError::invalid_input(
            "key_columns",
            format!(
                "{repeated} source keys match more than one existing row; Lance does not enforce key uniqueness, so resolve the duplicates before merging"
            ),
        ));
    }
    counts.matched_keys = source_keys.values().filter(|count| **count > 0).count() as u64;
    let distinct_source_keys = source_keys.len() as u64;
    counts.unmatched_source_rows =
        distinct_source_keys - counts.matched_keys + counts.null_key_source_rows;
    counts.expected_updates = match options.when_matched {
        MergeMatched::UpdateAll => counts.matched_keys,
        MergeMatched::DoNothing => 0,
    };
    counts.expected_inserts = match options.when_not_matched {
        MergeNotMatched::InsertAll => counts.unmatched_source_rows,
        MergeNotMatched::DoNothing => 0,
    };
    Ok(counts)
}
