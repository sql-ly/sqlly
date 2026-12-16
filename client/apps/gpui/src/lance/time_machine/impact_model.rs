//! Search impact: the same search on two versions, its overlap with diffed records, and the
//! after-restore verification re-run. Pure state; the view owns the async plumbing.

use std::collections::BTreeMap;

use sqlly_core::ResultColumn;
use sqlly_lance::history::{
    HistoryChange, MAX_VERSION_SEARCH_K, RestoreSearchVerification, SearchChangeCorrelation,
    SearchResultDiff, VersionSearchQuery, VersionSearchRequest, VersionSearchRun,
    correlate_search_with_record_changes, diff_search_results, verify_restore_search,
};
use sqlly_lance::mutation::CommitReceipt;
use sqlly_lance::{DistanceMetric, SearchMode};

use super::compare_backend::history_change;
use crate::lance::time_machine_model::{ComparisonCompleteness, VersionComparison};

pub const DEFAULT_IMPACT_K: usize = 10;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchImpactError {
    VersionsRequired,
    SameVersion,
    VectorColumnRequired,
    IdColumnRequired,
    QueryRecordRequired,
    KInvalid,
}

impl SearchImpactError {
    pub fn message_key(&self) -> &'static str {
        match self {
            Self::VersionsRequired => "lance.time_machine.impact_versions_required",
            Self::SameVersion => "lance.time_machine.impact_same_version",
            Self::VectorColumnRequired => "lance.time_machine.impact_vector_column_required",
            Self::IdColumnRequired => "lance.time_machine.impact_id_column_required",
            Self::QueryRecordRequired => "lance.time_machine.impact_query_record_required",
            Self::KInvalid => "lance.time_machine.impact_k_invalid",
        }
    }
}

/// What the user picked for the side-by-side search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchImpactDraft {
    pub vector_column: Option<String>,
    pub id_column: Option<String>,
    /// The record whose stored vector (at the base version) becomes the query.
    pub query_record: String,
    pub k: String,
}

impl Default for SearchImpactDraft {
    fn default() -> Self {
        Self {
            vector_column: None,
            id_column: None,
            query_record: String::new(),
            k: DEFAULT_IMPACT_K.to_string(),
        }
    }
}

impl SearchImpactDraft {
    fn parts(&self) -> Result<(String, String, String, usize), SearchImpactError> {
        let vector_column = self
            .vector_column
            .clone()
            .filter(|column| !column.is_empty())
            .ok_or(SearchImpactError::VectorColumnRequired)?;
        let id_column = self
            .id_column
            .clone()
            .filter(|column| !column.is_empty())
            .ok_or(SearchImpactError::IdColumnRequired)?;
        let query_record = self.query_record.trim();
        if query_record.is_empty() {
            return Err(SearchImpactError::QueryRecordRequired);
        }
        let k = self
            .k
            .trim()
            .parse::<usize>()
            .ok()
            .filter(|k| (1..=MAX_VERSION_SEARCH_K).contains(k))
            .ok_or(SearchImpactError::KInvalid)?;
        Ok((vector_column, id_column, query_record.to_owned(), k))
    }

    /// The exact search to run on both versions. The query vector is the selected record's
    /// vector at the base version, so the same vector is used on each side.
    pub fn request(
        &self,
        table: &str,
        base_version: Option<u64>,
        target_version: Option<u64>,
    ) -> Result<VersionSearchRequest, SearchImpactError> {
        let (Some(base), Some(target)) = (base_version, target_version) else {
            return Err(SearchImpactError::VersionsRequired);
        };
        if base == target {
            return Err(SearchImpactError::SameVersion);
        }
        let (vector_column, id_column, query_record, k) = self.parts()?;
        Ok(VersionSearchRequest {
            table: table.to_owned(),
            versions: vec![base, target],
            vector_column,
            id_column,
            query: VersionSearchQuery::Record {
                version: base,
                id: query_record,
            },
            k,
            metric: DistanceMetric::L2,
            mode: SearchMode::Exact,
            filter: None,
        })
    }
}

/// Columns whose Arrow type is a fixed-size or variable list of floats.
pub fn vector_columns(columns: &[ResultColumn]) -> Vec<String> {
    columns
        .iter()
        .filter(|column| {
            column.data_type.contains("List")
                && ["Float16", "Float32", "Float64"]
                    .iter()
                    .any(|float| column.data_type.contains(float))
        })
        .map(|column| column.name.clone())
        .collect()
}

/// Columns usable as a record ID: integers and strings.
pub fn id_columns(columns: &[ResultColumn]) -> Vec<String> {
    const ID_TYPES: [&str; 11] = [
        "Int8",
        "Int16",
        "Int32",
        "Int64",
        "UInt8",
        "UInt16",
        "UInt32",
        "UInt64",
        "Utf8",
        "LargeUtf8",
        "Utf8View",
    ];
    columns
        .iter()
        .filter(|column| ID_TYPES.contains(&column.data_type.as_str()))
        .map(|column| column.name.clone())
        .collect()
}

/// Why the overlap with diffed records cannot be shown for a search run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CorrelationUnavailable {
    NoComparison,
    DifferentVersions,
    KeyDiffersFromId,
}

impl CorrelationUnavailable {
    pub fn message_key(self) -> &'static str {
        match self {
            Self::NoComparison => "lance.time_machine.correlation_needs_comparison",
            Self::DifferentVersions => "lance.time_machine.correlation_versions_differ",
            Self::KeyDiffersFromId => "lance.time_machine.correlation_key_differs",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SearchImpact {
    pub run: VersionSearchRun,
    pub query_record: Option<String>,
    pub diff: SearchResultDiff,
    pub correlation: Result<SearchChangeCorrelation, CorrelationUnavailable>,
}

/// Diffs the base and target hit lists and, when the record diff is for the same versions and
/// keyed by the search's ID column, intersects result changes with diffed records.
pub fn build_impact(
    request: &VersionSearchRequest,
    run: VersionSearchRun,
    comparison: Option<&VersionComparison>,
) -> Option<SearchImpact> {
    let [base, target] = request.versions[..] else {
        return None;
    };
    let diff = diff_search_results(run.result(base)?, run.result(target)?);
    let correlation = correlate(&diff, &run.id_column, comparison);
    let query_record = match &request.query {
        VersionSearchQuery::Record { id, .. } => Some(id.clone()),
        VersionSearchQuery::Vector(_) => None,
    };
    Some(SearchImpact {
        run,
        query_record,
        diff,
        correlation,
    })
}

fn correlate(
    diff: &SearchResultDiff,
    id_column: &str,
    comparison: Option<&VersionComparison>,
) -> Result<SearchChangeCorrelation, CorrelationUnavailable> {
    let comparison = comparison.ok_or(CorrelationUnavailable::NoComparison)?;
    if comparison.base_version != diff.base_version
        || comparison.target_version != diff.target_version
    {
        return Err(CorrelationUnavailable::DifferentVersions);
    }
    if comparison.key_column != id_column {
        return Err(CorrelationUnavailable::KeyDiffersFromId);
    }
    let (changes, complete) = record_changes(comparison);
    Ok(correlate_search_with_record_changes(
        diff, &changes, complete,
    ))
}

/// Record keys and change kinds from a comparison, plus whether the diff covered every row.
pub fn record_changes(comparison: &VersionComparison) -> (BTreeMap<String, HistoryChange>, bool) {
    let changes = comparison
        .rows
        .iter()
        .map(|row| (row.key.clone(), history_change(row.kind)))
        .collect();
    let complete = comparison.completeness == ComparisonCompleteness::Complete
        && !comparison.cost.display_rows_truncated;
    (changes, complete)
}

/// The three versions an after-restore verification searches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestoreVerificationPlan {
    pub pre_restore_head: u64,
    pub restored_version: u64,
    pub new_head: u64,
}

impl RestoreVerificationPlan {
    pub fn from_receipt(receipt: &CommitReceipt) -> Option<Self> {
        let restored_version = receipt.restored_version?;
        let plan = Self {
            pre_restore_head: receipt.old_version,
            restored_version,
            new_head: receipt.new_version,
        };
        let distinct = plan.pre_restore_head != plan.restored_version
            && plan.pre_restore_head != plan.new_head
            && plan.restored_version != plan.new_head;
        distinct.then_some(plan)
    }

    /// Re-runs `search` (the last impact search, or the draft) on the three versions with the
    /// same query, so the before/after view uses the vector the regression was found with.
    pub fn request(&self, search: &VersionSearchRequest) -> VersionSearchRequest {
        VersionSearchRequest {
            versions: vec![self.pre_restore_head, self.restored_version, self.new_head],
            ..search.clone()
        }
    }

    pub fn verify(&self, run: &VersionSearchRun) -> Option<RestoreSearchVerification> {
        Some(verify_restore_search(
            run.result(self.pre_restore_head)?,
            run.result(self.restored_version)?,
            run.result(self.new_head)?,
        ))
    }
}

#[cfg(test)]
mod tests {
    use sqlly_lance::SearchExecution;
    use sqlly_lance::history::{
        RankMovementKind, RestoreSearchVerdict, VersionSearchHit, VersionSearchResult,
    };

    use super::*;
    use crate::lance::time_machine_model::{
        ComparisonCost, DiffCounts, RowChangeKind, VersionRowDiff,
    };

    fn draft() -> SearchImpactDraft {
        SearchImpactDraft {
            vector_column: Some("embedding".into()),
            id_column: Some("id".into()),
            query_record: " 1 ".into(),
            k: "3".into(),
        }
    }

    fn result(version: u64, ids: &[&str]) -> VersionSearchResult {
        VersionSearchResult {
            version,
            execution: SearchExecution::Exact,
            hits: ids
                .iter()
                .enumerate()
                .map(|(index, id)| VersionSearchHit {
                    id: (*id).into(),
                    rank: index + 1,
                    distance: Some(index as f32),
                })
                .collect(),
        }
    }

    fn run(results: Vec<VersionSearchResult>) -> VersionSearchRun {
        VersionSearchRun {
            table: "items".into(),
            vector_column: "embedding".into(),
            id_column: "id".into(),
            k: 3,
            metric: DistanceMetric::L2,
            mode: SearchMode::Exact,
            query_dimension: 2,
            results,
        }
    }

    fn comparison(key_column: &str, completeness: ComparisonCompleteness) -> VersionComparison {
        let row = |key: &str, kind| VersionRowDiff {
            key: key.into(),
            kind,
            before: None,
            after: None,
            changed_columns: Vec::new(),
        };
        let rows = vec![
            row("2", RowChangeKind::Changed),
            row("3", RowChangeKind::Unchanged),
            row("6", RowChangeKind::Added),
        ];
        VersionComparison {
            base_version: 1,
            target_version: 2,
            key_column: key_column.into(),
            columns: Vec::new(),
            schema: Vec::new(),
            counts: DiffCounts::from_rows(&rows),
            rows,
            completeness,
            cost: ComparisonCost::default(),
        }
    }

    #[test]
    fn column_pickers_offer_float_lists_as_vectors_and_scalars_as_ids() {
        let column = |name: &str, data_type: &str| ResultColumn {
            name: name.into(),
            data_type: data_type.into(),
            nullable: true,
        };
        let columns = [
            column("id", "Int64"),
            column("name", "Utf8"),
            column("fixed", "FixedSizeList(4 x Float32)"),
            column("variable", "List(Float64)"),
            column("tags", "List(Utf8)"),
            column("score", "Float64"),
        ];
        assert_eq!(vector_columns(&columns), ["fixed", "variable"]);
        assert_eq!(id_columns(&columns), ["id", "name"]);
    }

    #[test]
    fn draft_builds_an_exact_search_with_the_base_record_as_query() {
        let request = draft().request("items", Some(1), Some(2)).unwrap();
        assert_eq!(request.versions, [1, 2]);
        assert_eq!(request.k, 3);
        assert_eq!(request.mode, SearchMode::Exact);
        assert_eq!(
            request.query,
            VersionSearchQuery::Record {
                version: 1,
                id: "1".into()
            }
        );
    }

    #[test]
    fn draft_validation_names_the_missing_piece() {
        let cases = [
            (None, Some(2), draft(), SearchImpactError::VersionsRequired),
            (Some(2), Some(2), draft(), SearchImpactError::SameVersion),
            (
                Some(1),
                Some(2),
                SearchImpactDraft {
                    vector_column: None,
                    ..draft()
                },
                SearchImpactError::VectorColumnRequired,
            ),
            (
                Some(1),
                Some(2),
                SearchImpactDraft {
                    id_column: Some(String::new()),
                    ..draft()
                },
                SearchImpactError::IdColumnRequired,
            ),
            (
                Some(1),
                Some(2),
                SearchImpactDraft {
                    query_record: "  ".into(),
                    ..draft()
                },
                SearchImpactError::QueryRecordRequired,
            ),
            (
                Some(1),
                Some(2),
                SearchImpactDraft {
                    k: "0".into(),
                    ..draft()
                },
                SearchImpactError::KInvalid,
            ),
            (
                Some(1),
                Some(2),
                SearchImpactDraft {
                    k: (MAX_VERSION_SEARCH_K + 1).to_string(),
                    ..draft()
                },
                SearchImpactError::KInvalid,
            ),
        ];
        for (base, target, draft, expected) in cases {
            assert_eq!(draft.request("items", base, target).unwrap_err(), expected);
        }
    }

    #[test]
    fn impact_reports_rank_movement_and_overlap_with_changed_records() {
        let request = draft().request("items", Some(1), Some(2)).unwrap();
        let comparison = comparison("id", ComparisonCompleteness::Complete);
        let impact = build_impact(
            &request,
            run(vec![
                result(1, &["1", "2", "3"]),
                result(2, &["1", "6", "3"]),
            ]),
            Some(&comparison),
        )
        .unwrap();
        assert_eq!(impact.query_record.as_deref(), Some("1"));
        assert_eq!(impact.diff.count(RankMovementKind::Entered), 1);
        assert_eq!(impact.diff.count(RankMovementKind::Dropped), 1);
        let correlation = impact.correlation.unwrap();
        assert!(correlation.record_diff_complete);
        assert_eq!(
            correlation.diffed_records, 2,
            "unchanged rows are not diffed"
        );
        let overlapping = correlation
            .overlapping
            .iter()
            .map(|item| (item.movement.id.as_str(), item.record_change))
            .collect::<Vec<_>>();
        assert_eq!(
            overlapping,
            [("6", HistoryChange::Added), ("2", HistoryChange::Changed)]
        );
    }

    #[test]
    fn correlation_is_unavailable_or_marked_incomplete_when_the_diff_does_not_fit() {
        let request = draft().request("items", Some(1), Some(2)).unwrap();
        let searched = || run(vec![result(1, &["1"]), result(2, &["2"])]);
        let none = build_impact(&request, searched(), None).unwrap();
        assert_eq!(none.correlation, Err(CorrelationUnavailable::NoComparison));

        let keyed_by_label = comparison("label", ComparisonCompleteness::Complete);
        let mismatch = build_impact(&request, searched(), Some(&keyed_by_label)).unwrap();
        assert_eq!(
            mismatch.correlation,
            Err(CorrelationUnavailable::KeyDiffersFromId)
        );

        let mut other_versions = comparison("id", ComparisonCompleteness::Complete);
        other_versions.target_version = 3;
        let stale = build_impact(&request, searched(), Some(&other_versions)).unwrap();
        assert_eq!(
            stale.correlation,
            Err(CorrelationUnavailable::DifferentVersions)
        );

        let sampled = comparison(
            "id",
            ComparisonCompleteness::Partial {
                scanned_rows: 10,
                reason: "sample".into(),
            },
        );
        let partial = build_impact(&request, searched(), Some(&sampled)).unwrap();
        assert!(!partial.correlation.unwrap().record_diff_complete);

        let mut truncated = comparison("id", ComparisonCompleteness::Complete);
        truncated.cost.display_rows_truncated = true;
        assert!(!record_changes(&truncated).1);
        assert!(
            build_impact(&request, run(vec![result(1, &["1"])]), None).is_none(),
            "a run missing the target version yields no impact"
        );
    }

    #[test]
    fn restore_verification_reruns_the_same_query_on_three_versions() {
        let receipt = |old, new, restored| CommitReceipt {
            operation: sqlly_lance::mutation::MutationKind::Restore,
            operation_hash: "hash".into(),
            target: sqlly_lance::mutation::MutationTarget {
                backend: sqlly_lance::BackendKind::RawLance,
                path: "items.lance".into(),
                table: "items".into(),
            },
            old_version: old,
            new_version: new,
            affected_rows: 0,
            outcome: sqlly_lance::mutation::MutationOutcome::Restored,
            restored_version: restored,
            committed_at: chrono::Utc::now(),
        };
        assert_eq!(
            RestoreVerificationPlan::from_receipt(&receipt(2, 3, None)),
            None
        );
        assert_eq!(
            RestoreVerificationPlan::from_receipt(&receipt(2, 3, Some(2))),
            None
        );
        let plan = RestoreVerificationPlan::from_receipt(&receipt(2, 3, Some(1))).unwrap();
        let search = draft().request("items", Some(1), Some(2)).unwrap();
        let request = plan.request(&search);
        assert_eq!(request.versions, [2, 1, 3]);
        assert_eq!(request.query, search.query);

        let verified = plan
            .verify(&run(vec![
                result(2, &["1", "6", "3"]),
                result(1, &["1", "2", "3"]),
                result(3, &["1", "2", "3"]),
            ]))
            .unwrap();
        assert_eq!(
            verified.verdict,
            RestoreSearchVerdict::MatchesRestoredVersion
        );
        assert_eq!(verified.before_after.count(RankMovementKind::Entered), 1);
        let differs = plan
            .verify(&run(vec![
                result(2, &["1", "6", "3"]),
                result(1, &["1", "2", "3"]),
                result(3, &["1", "6", "3"]),
            ]))
            .unwrap();
        assert_eq!(
            differs.verdict,
            RestoreSearchVerdict::DiffersFromRestoredVersion
        );
        assert!(plan.verify(&run(vec![result(2, &["1"])])).is_none());
    }
}
