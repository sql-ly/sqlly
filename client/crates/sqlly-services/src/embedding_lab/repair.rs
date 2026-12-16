//! Batch-repair planning: a predicate that matches every anomalous row the
//! profile found in the chosen classes, or, when that cannot be guaranteed, a
//! review queue labeled as partial. Nothing here writes; the predicate is
//! handed to the mutation preview flow, which still needs user approval.

use std::collections::{BTreeMap, BTreeSet};

use arrow_array::Array;
use arrow_array::cast::AsArray;
use arrow_array::types::Int64Type;
use futures::TryStreamExt;
use serde::{Deserialize, Serialize};
use sqlly_lance::{CancellationToken, LanceAdapter, SqlRequest, SqlTable};

use super::rules::anomaly_count;
use super::scan::{AnomalyIdIndex, MAX_REPAIR_IDS};
use super::{AnomalyClass, EmbeddingLabError, EmbeddingProfileReport};

pub const DEFAULT_MAX_PREDICATE_IDS: usize = 1_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepairPolicy {
    pub classes: BTreeSet<AnomalyClass>,
    /// Largest ID list the predicate may inline; larger sets become a partial
    /// review queue instead.
    pub max_predicate_ids: usize,
}

impl RepairPolicy {
    /// Only the verified-invalid classes; unusual-but-valid classes must be
    /// opted into explicitly.
    pub fn verified_invalid() -> Self {
        Self {
            classes: [
                AnomalyClass::Missing,
                AnomalyClass::DimensionMismatch,
                AnomalyClass::NonFinite,
                AnomalyClass::Zero,
            ]
            .into_iter()
            .collect(),
            max_predicate_ids: DEFAULT_MAX_PREDICATE_IDS,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "coverage")]
pub enum RepairCoverage {
    /// The scan read every row at the version and the predicate lists every
    /// anomalous ID in the selected classes.
    CompleteTable,
    /// The predicate lists every anomalous ID among the rows the row budget
    /// allowed; later rows were not examined.
    ScannedRowsOnly { scanned_rows: usize },
    /// Too many IDs (or IDs not retained): only a bounded review queue is
    /// offered, and no predicate is generated.
    PartialReviewQueue { listed: usize, total: usize },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepairReviewEntry {
    pub id: String,
    pub classes: Vec<AnomalyClass>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BatchRepairPlan {
    pub table: String,
    pub resolved_version: u64,
    pub id_column: String,
    pub classes: BTreeSet<AnomalyClass>,
    pub predicate: Option<String>,
    pub coverage: RepairCoverage,
    /// Anomalies counted per selected class (exact over the profiled rows).
    pub class_counts: BTreeMap<AnomalyClass, usize>,
    /// Distinct IDs the predicate or queue lists.
    pub listed_ids: usize,
    pub review_queue: Vec<RepairReviewEntry>,
    /// English text of `caveat_kinds`, kept for JSON and the CLI.
    pub caveats: Vec<String>,
    /// The same caveats as data, so a UI can word them in its own language.
    #[serde(default)]
    pub caveat_kinds: Vec<RepairCaveat>,
}

/// One caveat on a repair plan, with its numbers, independent of language.
/// [`RepairCaveat::english`] is the text the plan's `caveats` hold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RepairCaveat {
    PartialReviewQueue { listed: usize, total: usize },
    RowBudget { scanned_rows: usize },
    UnusualClasses,
    DuplicateKeepsFirst,
}

impl RepairCaveat {
    pub fn english(&self) -> String {
        match self {
            Self::PartialReviewQueue { listed, total } => format!(
                "Partial review queue: {listed} of at least {total} anomalous rows are listed. No predicate is generated because it would not cover the whole class."
            ),
            Self::RowBudget { scanned_rows } => format!(
                "The row budget stopped the scan after {scanned_rows} rows; anomalies in later rows are not in this predicate."
            ),
            Self::UnusualClasses => {
                "Some selected classes are unusual rather than invalid; review rows before removing them."
                    .to_owned()
            }
            Self::DuplicateKeepsFirst => {
                "Duplicate repair keeps the first member of each group and lists the rest.".to_owned()
            }
        }
    }
}

pub(super) fn plan(
    report: &EmbeddingProfileReport,
    ids: &AnomalyIdIndex,
    id_is_numeric: bool,
    policy: &RepairPolicy,
) -> Result<BatchRepairPlan, EmbeddingLabError> {
    if policy.classes.is_empty() {
        return Err(EmbeddingLabError::InvalidInput(
            "choose at least one anomaly class to repair".to_owned(),
        ));
    }
    if policy.max_predicate_ids == 0 || policy.max_predicate_ids > MAX_REPAIR_IDS {
        return Err(EmbeddingLabError::InvalidInput(format!(
            "max_predicate_ids must be in 1..={MAX_REPAIR_IDS}"
        )));
    }
    let mut by_id: BTreeMap<&str, Vec<AnomalyClass>> = BTreeMap::new();
    let mut class_counts = BTreeMap::new();
    let mut complete = true;
    for class in &policy.classes {
        class_counts.insert(*class, anomaly_count(report, *class));
        complete &= ids.is_complete_for(*class);
        for id in ids.ids.get(class).into_iter().flatten() {
            by_id.entry(id.as_str()).or_default().push(*class);
        }
    }
    let review_queue: Vec<RepairReviewEntry> = by_id
        .iter()
        .take(policy.max_predicate_ids)
        .map(|(id, classes)| RepairReviewEntry {
            id: (*id).to_owned(),
            classes: classes.clone(),
        })
        .collect();
    let total_ids = by_id.len();
    let mut caveats = Vec::new();

    let (predicate, coverage) = if !complete || total_ids > policy.max_predicate_ids {
        caveats.push(RepairCaveat::PartialReviewQueue {
            listed: review_queue.len(),
            total: class_counts.values().sum::<usize>().max(total_ids),
        });
        (
            None,
            RepairCoverage::PartialReviewQueue {
                listed: review_queue.len(),
                total: class_counts.values().sum::<usize>().max(total_ids),
            },
        )
    } else if total_ids == 0 {
        (
            None,
            if report.bounded_by_row_budget {
                RepairCoverage::ScannedRowsOnly {
                    scanned_rows: report.scanned_rows,
                }
            } else {
                RepairCoverage::CompleteTable
            },
        )
    } else {
        let predicate = id_predicate(&report.id_column, by_id.keys().copied(), id_is_numeric);
        let coverage = if report.bounded_by_row_budget {
            caveats.push(RepairCaveat::RowBudget {
                scanned_rows: report.scanned_rows,
            });
            RepairCoverage::ScannedRowsOnly {
                scanned_rows: report.scanned_rows,
            }
        } else {
            RepairCoverage::CompleteTable
        };
        (Some(predicate), coverage)
    };
    if policy
        .classes
        .iter()
        .any(|class| !class.is_verified_invalid())
    {
        caveats.push(RepairCaveat::UnusualClasses);
    }
    if policy.classes.contains(&AnomalyClass::DuplicateVector) {
        caveats.push(RepairCaveat::DuplicateKeepsFirst);
    }

    Ok(BatchRepairPlan {
        table: report.table.clone(),
        resolved_version: report.resolved_version,
        id_column: report.id_column.clone(),
        classes: policy.classes.clone(),
        predicate,
        coverage,
        class_counts,
        listed_ids: review_queue.len(),
        review_queue,
        caveats: caveats.iter().map(RepairCaveat::english).collect(),
        caveat_kinds: caveats,
    })
}

pub(super) fn id_predicate<'a>(
    id_column: &str,
    ids: impl Iterator<Item = &'a str>,
    id_is_numeric: bool,
) -> String {
    let quoted = ids
        .map(|id| {
            if id_is_numeric && id.parse::<i128>().is_ok() {
                id.to_owned()
            } else {
                format!("'{}'", id.replace('\'', "''"))
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    let quoted_col = format!("\"{}\"", id_column.replace('"', "\"\""));
    format!("{quoted_col} IN ({quoted})")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepairPredicatePreview {
    pub version: u64,
    /// Rows the engine reports matching the predicate at the pinned version.
    pub matched_rows: u64,
    /// Distinct IDs the plan listed.
    pub listed_ids: usize,
    /// More matched rows than listed IDs means the ID column is not unique.
    pub id_column_not_unique: bool,
}

/// Counts what the predicate matches at the plan's pinned version, read-only.
pub async fn preview_repair_predicate(
    adapter: &LanceAdapter,
    plan: &BatchRepairPlan,
    cancellation: &CancellationToken,
) -> Result<RepairPredicatePreview, EmbeddingLabError> {
    let Some(predicate) = plan.predicate.as_deref() else {
        return Err(EmbeddingLabError::InvalidInput(
            "this repair plan has no predicate to preview".to_owned(),
        ));
    };
    let table = SqlTable {
        table: plan.table.clone(),
        alias: Some("repair_target".to_owned()),
        version: Some(plan.resolved_version),
    };
    let sql = format!("SELECT COUNT(*) AS matched FROM repair_target WHERE {predicate}");
    let result = adapter
        .execute_sql(SqlRequest::new(sql, vec![table]), cancellation.clone())
        .await?;
    let mut stream = result.stream;
    let mut matched = None;
    while let Some(batch) = stream.try_next().await? {
        if batch.num_rows() > 0
            && let Some(column) = batch.columns().first()
            && let Some(counts) = column.as_primitive_opt::<Int64Type>()
            && !counts.is_null(0)
        {
            matched = Some(counts.value(0).max(0) as u64);
        }
    }
    let matched_rows = matched.ok_or_else(|| {
        EmbeddingLabError::InvalidInput("the engine returned no count for the predicate".to_owned())
    })?;
    Ok(RepairPredicatePreview {
        version: plan.resolved_version,
        matched_rows,
        listed_ids: plan.listed_ids,
        id_column_not_unique: matched_rows > plan.listed_ids as u64,
    })
}
