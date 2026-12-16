//! Runs one exact vector search against several retained versions and compares the hit lists.
//!
//! The comparison only describes how the top-K results differ between versions. Overlap with
//! changed records is reported as correlation, never as the cause of a retrieval change.

use std::collections::{BTreeMap, BTreeSet};

use arrow::util::display::{ArrayFormatter, FormatOptions};
use arrow_array::cast::AsArray;
use arrow_array::types::{Float16Type, Float32Type, Float64Type};
use arrow_array::{Array, ArrayRef, RecordBatch};
use arrow_schema::DataType;
use futures::StreamExt;

use super::{HistoryChange, HistoryError, HistoryResult};
use crate::{
    BatchStream, CancellationToken, DistanceMetric, LanceAdapter, SearchExecution, SearchMode,
    SearchRequest, SqlRequest, SqlTable,
};

/// Most versions one search comparison may pin (base, target, and restore verification).
pub const MAX_VERSION_SEARCH_VERSIONS: usize = 4;
/// Largest K for a version search; hit lists are materialized in memory.
pub const MAX_VERSION_SEARCH_K: usize = 1_000;
const DISTANCE_COLUMN: &str = "_distance";
const QUERY_ALIAS: &str = "__sqlly_version_query";

/// Where the query vector comes from.
#[derive(Debug, Clone, PartialEq)]
pub enum VersionSearchQuery {
    /// A literal query vector supplied by the caller.
    Vector(Vec<f32>),
    /// The vector stored for one record at one version. The same vector is then used against
    /// every searched version, so differences come from the data rather than from the query.
    Record { version: u64, id: String },
}

#[derive(Debug, Clone, PartialEq)]
pub struct VersionSearchRequest {
    pub table: String,
    pub versions: Vec<u64>,
    pub vector_column: String,
    pub id_column: String,
    pub query: VersionSearchQuery,
    pub k: usize,
    pub metric: DistanceMetric,
    pub mode: SearchMode,
    pub filter: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VersionSearchHit {
    /// The canonical text of the ID cell; matches `HistoryKey` display for one key column.
    pub id: String,
    /// One-based rank in the version's result list.
    pub rank: usize,
    pub distance: Option<f32>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VersionSearchResult {
    pub version: u64,
    pub execution: SearchExecution,
    pub hits: Vec<VersionSearchHit>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VersionSearchRun {
    pub table: String,
    pub vector_column: String,
    pub id_column: String,
    pub k: usize,
    pub metric: DistanceMetric,
    pub mode: SearchMode,
    pub query_dimension: usize,
    pub results: Vec<VersionSearchResult>,
}

impl VersionSearchRun {
    pub fn result(&self, version: u64) -> Option<&VersionSearchResult> {
        self.results.iter().find(|result| result.version == version)
    }
}

/// Searches every requested version with the same query vector, K, metric and filter.
///
/// Each search is version-pinned and read-only. Exact mode is the default the UI uses so that
/// result differences are attributable to data changes rather than ANN recall.
pub async fn search_versions(
    adapter: &LanceAdapter,
    request: VersionSearchRequest,
    cancellation: CancellationToken,
) -> HistoryResult<VersionSearchRun> {
    validate(&request)?;
    let vector = match &request.query {
        VersionSearchQuery::Vector(vector) => vector.clone(),
        VersionSearchQuery::Record { version, id } => {
            record_vector(adapter, &request, *version, id, &cancellation).await?
        }
    };
    if vector.is_empty() || vector.iter().any(|value| !value.is_finite()) {
        return Err(HistoryError::invalid(
            "query",
            "the query vector must be nonempty and finite",
        ));
    }
    let mut results = Vec::with_capacity(request.versions.len());
    for version in &request.versions {
        let mut search = SearchRequest::new(&request.table, &request.vector_column, vector.clone());
        search.version = Some(*version);
        search.k = request.k;
        search.metric = request.metric;
        search.mode = request.mode;
        search.filter = request.filter.clone();
        search.projection = vec![request.id_column.clone()];
        let result = adapter.search(search, cancellation.clone()).await?;
        let hits = collect_hits(result.stream, &request.id_column, request.k).await?;
        results.push(VersionSearchResult {
            version: *version,
            execution: result.provenance.execution,
            hits,
        });
    }
    Ok(VersionSearchRun {
        table: request.table,
        vector_column: request.vector_column,
        id_column: request.id_column,
        k: request.k,
        metric: request.metric,
        mode: request.mode,
        query_dimension: vector.len(),
        results,
    })
}

fn validate(request: &VersionSearchRequest) -> HistoryResult<()> {
    if request.versions.is_empty() || request.versions.len() > MAX_VERSION_SEARCH_VERSIONS {
        return Err(HistoryError::invalid(
            "versions",
            format!("search between 1 and {MAX_VERSION_SEARCH_VERSIONS} versions"),
        ));
    }
    if request.versions.contains(&0) {
        return Err(HistoryError::invalid("versions", "versions start at 1"));
    }
    let distinct = request.versions.iter().collect::<BTreeSet<_>>();
    if distinct.len() != request.versions.len() {
        return Err(HistoryError::invalid(
            "versions",
            "versions must be distinct",
        ));
    }
    if request.k == 0 || request.k > MAX_VERSION_SEARCH_K {
        return Err(HistoryError::invalid(
            "k",
            format!("K must be in 1..={MAX_VERSION_SEARCH_K}"),
        ));
    }
    for (parameter, value) in [
        ("vector_column", &request.vector_column),
        ("id_column", &request.id_column),
    ] {
        if value.trim().is_empty() || value.contains('\0') {
            return Err(HistoryError::invalid(parameter, "column name is required"));
        }
    }
    if let VersionSearchQuery::Record { version, id } = &request.query {
        if *version == 0 {
            return Err(HistoryError::invalid("query", "versions start at 1"));
        }
        if id.is_empty() || id.contains('\0') {
            return Err(HistoryError::invalid("query", "a record ID is required"));
        }
    }
    Ok(())
}

async fn record_vector(
    adapter: &LanceAdapter,
    request: &VersionSearchRequest,
    version: u64,
    id: &str,
    cancellation: &CancellationToken,
) -> HistoryResult<Vec<f32>> {
    let sql = format!(
        "SELECT {} FROM {} WHERE CAST({} AS VARCHAR) = {} LIMIT 2",
        quote_identifier(&request.vector_column),
        quote_identifier(QUERY_ALIAS),
        quote_identifier(&request.id_column),
        quote_literal(id),
    );
    let result = adapter
        .execute_sql(
            SqlRequest::new(
                sql,
                vec![SqlTable {
                    table: request.table.clone(),
                    alias: Some(QUERY_ALIAS.into()),
                    version: Some(version),
                }],
            ),
            cancellation.clone(),
        )
        .await?;
    let mut stream = result.stream;
    let mut found = Vec::new();
    while let Some(batch) = stream.next().await {
        let batch = batch?;
        let column = batch.column(0);
        for row in 0..batch.num_rows() {
            found.push(vector_value(column, row));
            if found.len() > 1 {
                return Err(HistoryError::invalid(
                    "query",
                    format!("record ID `{id}` matches more than one row at version {version}"),
                ));
            }
        }
    }
    match found.pop() {
        Some(Some(vector)) => Ok(vector),
        Some(None) => Err(HistoryError::invalid(
            "query",
            format!("record `{id}` has a null or non-numeric vector at version {version}"),
        )),
        None => Err(HistoryError::invalid(
            "query",
            format!("record ID `{id}` was not found at version {version}"),
        )),
    }
}

/// Reads one row of a fixed-size or variable list of floats as an `f32` vector.
pub(crate) fn vector_value(array: &ArrayRef, row: usize) -> Option<Vec<f32>> {
    if array.is_null(row) {
        return None;
    }
    let values = match array.data_type() {
        DataType::FixedSizeList(_, _) => array.as_fixed_size_list().value(row),
        DataType::List(_) => array.as_list::<i32>().value(row),
        DataType::LargeList(_) => array.as_list::<i64>().value(row),
        _ => return None,
    };
    if values.null_count() > 0 {
        return None;
    }
    match values.data_type() {
        DataType::Float32 => Some(values.as_primitive::<Float32Type>().values().to_vec()),
        DataType::Float64 => Some(
            values
                .as_primitive::<Float64Type>()
                .values()
                .iter()
                .map(|value| *value as f32)
                .collect(),
        ),
        DataType::Float16 => Some(
            values
                .as_primitive::<Float16Type>()
                .values()
                .iter()
                .map(|value| value.to_f32())
                .collect(),
        ),
        _ => None,
    }
}

async fn collect_hits(
    mut stream: BatchStream,
    id_column: &str,
    k: usize,
) -> HistoryResult<Vec<VersionSearchHit>> {
    let mut hits = Vec::new();
    while let Some(batch) = stream.next().await {
        let batch = batch?;
        append_hits(&batch, id_column, k, &mut hits)?;
        if hits.len() >= k {
            break;
        }
    }
    Ok(hits)
}

fn append_hits(
    batch: &RecordBatch,
    id_column: &str,
    k: usize,
    hits: &mut Vec<VersionSearchHit>,
) -> HistoryResult<()> {
    let ids = batch.column_by_name(id_column).ok_or_else(|| {
        HistoryError::invalid("id_column", format!("search output lacks `{id_column}`"))
    })?;
    let formatter = ArrayFormatter::try_new(ids.as_ref(), &FormatOptions::default())
        .map_err(|error| HistoryError::arrow("format search hit id", error))?;
    let distances = batch
        .column_by_name(DISTANCE_COLUMN)
        .and_then(|column| column.as_primitive_opt::<Float32Type>().cloned());
    for row in 0..batch.num_rows() {
        if hits.len() >= k {
            break;
        }
        let id = formatter.value(row).to_string();
        let distance = distances
            .as_ref()
            .and_then(|distances| (!distances.is_null(row)).then(|| distances.value(row)));
        hits.push(VersionSearchHit {
            id,
            rank: hits.len() + 1,
            distance,
        });
    }
    Ok(())
}

fn quote_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

fn quote_literal(literal: &str) -> String {
    format!("'{}'", literal.replace('\'', "''"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RankMovementKind {
    /// In the target list but not the base list.
    Entered,
    /// In the base list but not the target list.
    Dropped,
    /// Ranked higher (smaller rank number) in the target list.
    MovedUp,
    /// Ranked lower in the target list.
    MovedDown,
    Unchanged,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RankMovement {
    pub id: String,
    pub base_rank: Option<usize>,
    pub target_rank: Option<usize>,
    pub base_distance: Option<f32>,
    pub target_distance: Option<f32>,
}

impl RankMovement {
    pub fn kind(&self) -> RankMovementKind {
        match (self.base_rank, self.target_rank) {
            (None, Some(_)) => RankMovementKind::Entered,
            (Some(_), None) => RankMovementKind::Dropped,
            (Some(base), Some(target)) if target < base => RankMovementKind::MovedUp,
            (Some(base), Some(target)) if target > base => RankMovementKind::MovedDown,
            _ => RankMovementKind::Unchanged,
        }
    }

    /// Positive when the record moved up (toward rank 1) in the target list.
    pub fn rank_delta(&self) -> Option<i64> {
        Some(self.base_rank? as i64 - self.target_rank? as i64)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SearchResultDiff {
    pub base_version: u64,
    pub target_version: u64,
    /// Target-list order first, then records that dropped out in base-list order.
    pub movements: Vec<RankMovement>,
    pub base_hits: usize,
    pub target_hits: usize,
    /// Records present in both top-K lists.
    pub shared: usize,
}

impl SearchResultDiff {
    pub fn count(&self, kind: RankMovementKind) -> usize {
        self.movements
            .iter()
            .filter(|movement| movement.kind() == kind)
            .count()
    }

    /// True when both lists hold the same records at the same ranks.
    pub fn is_identical(&self) -> bool {
        self.base_hits == self.target_hits
            && self
                .movements
                .iter()
                .all(|movement| movement.kind() == RankMovementKind::Unchanged)
    }

    /// Shared records divided by the base list's length; `None` for an empty base list.
    pub fn overlap_ratio(&self) -> Option<f64> {
        (self.base_hits > 0).then(|| self.shared as f64 / self.base_hits as f64)
    }
}

/// Compares two hit lists by record ID. Duplicate IDs in one list keep their first rank.
pub fn diff_search_results(
    base: &VersionSearchResult,
    target: &VersionSearchResult,
) -> SearchResultDiff {
    let base_by_id = first_ranks(&base.hits);
    let target_by_id = first_ranks(&target.hits);
    let mut movements = Vec::new();
    let mut seen = BTreeSet::new();
    for hit in &target.hits {
        if !seen.insert(hit.id.as_str()) {
            continue;
        }
        let base_hit = base_by_id.get(hit.id.as_str());
        movements.push(RankMovement {
            id: hit.id.clone(),
            base_rank: base_hit.map(|hit| hit.rank),
            target_rank: Some(hit.rank),
            base_distance: base_hit.and_then(|hit| hit.distance),
            target_distance: hit.distance,
        });
    }
    for hit in &base.hits {
        if target_by_id.contains_key(hit.id.as_str()) || !seen.insert(hit.id.as_str()) {
            continue;
        }
        movements.push(RankMovement {
            id: hit.id.clone(),
            base_rank: Some(hit.rank),
            target_rank: None,
            base_distance: hit.distance,
            target_distance: None,
        });
    }
    let shared = base_by_id
        .keys()
        .filter(|id| target_by_id.contains_key(*id))
        .count();
    SearchResultDiff {
        base_version: base.version,
        target_version: target.version,
        movements,
        base_hits: base_by_id.len(),
        target_hits: target_by_id.len(),
        shared,
    }
}

fn first_ranks(hits: &[VersionSearchHit]) -> BTreeMap<&str, &VersionSearchHit> {
    let mut by_id = BTreeMap::new();
    for hit in hits {
        by_id.entry(hit.id.as_str()).or_insert(hit);
    }
    by_id
}

/// A result change whose record also changed between the versions.
#[derive(Debug, Clone, PartialEq)]
pub struct CorrelatedMovement {
    pub movement: RankMovement,
    pub record_change: HistoryChange,
}

/// Overlap between retrieval result changes and diffed records. This is correlation only: a
/// changed record that moved in the results is a lead to inspect, not proof it caused the move.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchChangeCorrelation {
    /// Result changes (entered, dropped or moved) in the search diff.
    pub result_changes: usize,
    /// Result changes whose record was added, removed or changed in the record diff.
    pub overlapping: Vec<CorrelatedMovement>,
    /// Changed records in the record diff that were checked.
    pub diffed_records: usize,
    /// False when the record diff was partial, sampled, filtered or truncated, so a missing
    /// overlap may be a record the diff never examined.
    pub record_diff_complete: bool,
}

pub fn correlate_search_with_record_changes(
    diff: &SearchResultDiff,
    record_changes: &BTreeMap<String, HistoryChange>,
    record_diff_complete: bool,
) -> SearchChangeCorrelation {
    let diffed_records = record_changes
        .values()
        .filter(|change| **change != HistoryChange::Unchanged)
        .count();
    let mut result_changes = 0;
    let mut overlapping = Vec::new();
    for movement in &diff.movements {
        if movement.kind() == RankMovementKind::Unchanged {
            continue;
        }
        result_changes += 1;
        if let Some(&record_change) = record_changes
            .get(&movement.id)
            .filter(|change| **change != HistoryChange::Unchanged)
        {
            overlapping.push(CorrelatedMovement {
                movement: movement.clone(),
                record_change,
            });
        }
    }
    SearchChangeCorrelation {
        result_changes,
        overlapping,
        diffed_records,
        record_diff_complete,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreSearchVerdict {
    /// The new head returns the same records with the same distances as the restored version.
    MatchesRestoredVersion,
    /// The new head's results differ from the restored version's results.
    DiffersFromRestoredVersion,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RestoreSearchVerification {
    pub verdict: RestoreSearchVerdict,
    /// Pre-restore head vs new head: what the restore changed for this search.
    pub before_after: SearchResultDiff,
    /// Restored version vs new head: expected to be identical.
    pub against_restored: SearchResultDiff,
}

/// Checks a restore by re-running the same search on the pre-restore head, the restored version
/// and the new head. Distances must match exactly, so ties may reorder without failing.
pub fn verify_restore_search(
    pre_restore: &VersionSearchResult,
    restored: &VersionSearchResult,
    new_head: &VersionSearchResult,
) -> RestoreSearchVerification {
    let against_restored = diff_search_results(restored, new_head);
    let same_records = against_restored.base_hits == against_restored.target_hits
        && against_restored.movements.iter().all(|movement| {
            match (movement.base_rank, movement.target_rank) {
                (Some(_), Some(_)) => {
                    movement.base_distance.map(f32::to_bits)
                        == movement.target_distance.map(f32::to_bits)
                }
                _ => false,
            }
        });
    RestoreSearchVerification {
        verdict: if same_records {
            RestoreSearchVerdict::MatchesRestoredVersion
        } else {
            RestoreSearchVerdict::DiffersFromRestoredVersion
        },
        before_after: diff_search_results(pre_restore, new_head),
        against_restored,
    }
}
