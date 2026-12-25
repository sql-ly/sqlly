//! Pure state for candidate-index comparison, fragment statistics, sampled
//! distribution estimates and parsed execution plans. Rows come only from
//! recorded outcomes; nothing here estimates or fills a missing number.
//! Nothing here touches GPUI.

use std::path::PathBuf;

use sqlly_lance::ddl::IndexBuildSpec;
use sqlly_services::index_lab::{
    CandidateBuildRequest, CandidateComparison, CandidateIndexSpec, CandidateOutcome,
    FragmentStatistics, IndexLabMode, IndexLabRequest, MAX_CANDIDATES, ParsedPlan,
    PlanOperatorCategory,
};

use super::index_lab_model::{ChartPoint, ConfigurationRow, configuration_rows};
use crate::lance::lab_backend::IndexCandidate;

/// The candidate list the user builds before a comparison. Ids are `c1`,
/// `c2`, … and never reused within the list, so frontier ids stay readable.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CandidateList {
    pub candidates: Vec<CandidateIndexSpec>,
    next: usize,
}

impl CandidateList {
    pub fn add(&mut self, candidate: IndexCandidate) -> bool {
        if self.candidates.len() >= MAX_CANDIDATES
            || self.candidates.iter().any(|existing| {
                existing.column == candidate.column && existing.spec == candidate.spec
            })
        {
            return false;
        }
        self.next += 1;
        self.candidates.push(CandidateIndexSpec {
            id: format!("c{}", self.next),
            column: candidate.column,
            name: candidate.name,
            spec: candidate.spec,
        });
        true
    }

    pub fn remove(&mut self, index: usize) -> bool {
        if index < self.candidates.len() {
            self.candidates.remove(index);
            true
        } else {
            false
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateValidation {
    NoCandidates,
    Workspace,
}

/// A fresh default workspace under the system temp directory. It does not
/// exist yet, which the comparison accepts.
pub fn default_workspace() -> String {
    std::env::temp_dir()
        .join("sqlly-index-candidates")
        .join(uuid::Uuid::new_v4().simple().to_string())
        .display()
        .to_string()
}

pub fn candidate_request(
    table: &str,
    workspace: &str,
    capacity_limit_bytes: u64,
    candidates: &CandidateList,
    benchmark: &IndexLabRequest,
) -> Result<CandidateBuildRequest, CandidateValidation> {
    if candidates.candidates.is_empty() {
        return Err(CandidateValidation::NoCandidates);
    }
    let workspace = PathBuf::from(workspace.trim());
    if workspace.as_os_str().is_empty() || !workspace.is_absolute() {
        return Err(CandidateValidation::Workspace);
    }
    let mut benchmark = benchmark.clone();
    // Candidates are built on the copy's head; the benchmark follows it.
    benchmark.version = None;
    Ok(CandidateBuildRequest {
        table: table.to_owned(),
        workspace,
        capacity_limit_bytes,
        candidates: candidates.candidates.clone(),
        benchmark,
    })
}

pub fn spec_text(spec: &IndexBuildSpec) -> String {
    match spec {
        IndexBuildSpec::IvfFlat {
            num_partitions,
            metric,
        } => format!("IVF_FLAT partitions={num_partitions} metric={metric:?}"),
        IndexBuildSpec::IvfPq {
            num_partitions,
            num_sub_vectors,
            metric,
            ..
        } => format!(
            "IVF_PQ partitions={num_partitions} sub_vectors={num_sub_vectors} metric={metric:?}"
        ),
        IndexBuildSpec::IvfSq {
            num_partitions,
            metric,
        } => format!("IVF_SQ partitions={num_partitions} metric={metric:?}"),
        IndexBuildSpec::IvfHnswSq {
            num_partitions,
            metric,
            ..
        } => format!("IVF_HNSW_SQ partitions={num_partitions} metric={metric:?}"),
        IndexBuildSpec::IvfHnswPq {
            num_partitions,
            metric,
            ..
        } => format!("IVF_HNSW_PQ partitions={num_partitions} metric={metric:?}"),
        IndexBuildSpec::BTree => "BTREE".into(),
        IndexBuildSpec::Bitmap => "BITMAP".into(),
        IndexBuildSpec::LabelList => "LABEL_LIST".into(),
        IndexBuildSpec::FullText => "FTS".into(),
        IndexBuildSpec::FullTextConfigured {
            with_position,
            stem,
            ..
        } => format!("FTS (pos={with_position}, stem={stem})"),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct OutcomeRow {
    pub id: String,
    pub column: String,
    pub spec: String,
    pub copy_seconds: f64,
    pub build_seconds: Option<f64>,
    pub index_size_bytes: Option<u64>,
    /// Approximate configurations the candidate's benchmark recorded.
    pub configurations: usize,
    pub error: Option<String>,
}

pub fn outcome_rows(comparison: &CandidateComparison) -> Vec<OutcomeRow> {
    comparison
        .outcomes
        .iter()
        .map(|outcome| OutcomeRow {
            id: outcome.candidate.id.clone(),
            column: outcome.candidate.column.clone(),
            spec: spec_text(&outcome.candidate.spec),
            copy_seconds: outcome.copy_seconds,
            build_seconds: outcome.build_seconds,
            index_size_bytes: outcome.index_size_bytes,
            configurations: outcome.report.as_ref().map_or(0, |report| {
                report
                    .configurations
                    .iter()
                    .filter(|c| c.configuration.mode == IndexLabMode::Approximate)
                    .count()
            }),
            error: outcome.error.clone(),
        })
        .collect()
}

/// Approximate configurations of every successful candidate, with the
/// comparison's cross-candidate frontier flags (ids `<candidate>/<config>`).
pub fn comparison_rows(comparison: &CandidateComparison) -> Vec<ConfigurationRow> {
    let mut rows = Vec::new();
    for outcome in &comparison.outcomes {
        let Some(report) = &outcome.report else {
            continue;
        };
        for mut row in configuration_rows(report) {
            if row.mode != IndexLabMode::Approximate {
                continue;
            }
            row.id = format!("{}/{}", outcome.candidate.id, row.id);
            let entry = comparison
                .frontier
                .iter()
                .find(|entry| entry.configuration_id == row.id);
            row.pareto = entry.map(|entry| entry.included && entry.pareto_optimal);
            row.dominated_by = entry
                .map(|entry| entry.dominated_by.clone())
                .unwrap_or_default();
            row.exclusion = entry.and_then(|entry| entry.exclusion_reason.clone());
            rows.push(row);
        }
    }
    rows
}

/// Chart points from recorded recall and p50 latency only; frontier
/// entries without both measurements are left out, not drawn at zero.
pub fn comparison_chart(rows: &[ConfigurationRow]) -> Vec<ChartPoint> {
    rows.iter()
        .filter(|row| row.pareto.is_some())
        .filter_map(|row| {
            Some(ChartPoint {
                id: row.id.clone(),
                recall: row.recall?,
                latency_ms: row.p50_ms?,
                pareto: row.pareto == Some(true),
            })
        })
        .collect()
}

/// The candidate behind a successful outcome, ready for the reviewed
/// catalog apply on the real dataset.
pub fn applicable_candidate(outcome: &CandidateOutcome) -> Option<IndexCandidate> {
    (outcome.error.is_none() && outcome.report.is_some()).then(|| IndexCandidate {
        column: outcome.candidate.column.clone(),
        name: outcome.candidate.name.clone(),
        spec: outcome.candidate.spec.clone(),
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct FragmentRow {
    pub id: u64,
    pub physical_rows: u64,
    pub deleted_rows: u64,
    pub live_rows: u64,
    pub data_files: usize,
    pub bytes: Option<u64>,
}

pub fn fragment_rows(statistics: &FragmentStatistics) -> Vec<FragmentRow> {
    statistics
        .fragments
        .iter()
        .map(|fragment| FragmentRow {
            id: fragment.id,
            physical_rows: fragment.physical_rows,
            deleted_rows: fragment.deleted_rows,
            live_rows: fragment.live_rows,
            data_files: fragment.data_files,
            bytes: fragment.data_file_bytes,
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanRow {
    /// The operator indented by its depth so the tree reads in a grid.
    pub operator: String,
    pub category: PlanOperatorCategory,
    pub parsed: bool,
    pub properties: String,
    pub metrics: String,
}

pub fn plan_rows(plan: &ParsedPlan) -> Vec<PlanRow> {
    let join = |map: &std::collections::BTreeMap<String, String>| {
        map.iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    plan.nodes
        .iter()
        .map(|node| PlanRow {
            operator: format!("{}{}", "  ".repeat(node.depth), node.operator),
            category: node.category,
            parsed: node.category != PlanOperatorCategory::Unknown,
            properties: join(&node.properties),
            metrics: join(&node.metrics),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use sqlly_lance::DistanceMetric;
    use sqlly_services::index_lab::parse_execution_plan;

    use super::*;

    fn ivf(partitions: u32) -> IndexCandidate {
        IndexCandidate {
            column: "vector".into(),
            name: None,
            spec: IndexBuildSpec::IvfFlat {
                num_partitions: partitions,
                metric: DistanceMetric::L2,
            },
        }
    }

    #[test]
    fn candidate_list_numbers_ids_rejects_duplicates_and_caps_the_count() {
        let mut list = CandidateList::default();
        assert!(list.add(ivf(4)));
        assert!(!list.add(ivf(4)), "the same spec twice is one candidate");
        assert!(list.add(ivf(8)));
        assert!(list.remove(0));
        assert!(list.add(ivf(16)));
        let ids: Vec<&str> = list.candidates.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["c2", "c3"], "ids are never reused");
        for partitions in 32..64 {
            list.add(ivf(partitions));
        }
        assert_eq!(list.candidates.len(), MAX_CANDIDATES);
        assert!(!list.remove(MAX_CANDIDATES));
    }

    #[test]
    fn candidate_request_needs_candidates_and_an_absolute_workspace() {
        let query_set = sqlly_services::index_lab::SeededQuerySet {
            seed: 1,
            candidate_count: 0,
            max_queries: 1,
            queries: Vec::new(),
        };
        let benchmark = IndexLabRequest::new("items", "vector", "id", query_set);
        let mut list = CandidateList::default();
        assert_eq!(
            candidate_request("items", "/tmp/ws", 1, &list, &benchmark).err(),
            Some(CandidateValidation::NoCandidates)
        );
        list.add(ivf(4));
        assert_eq!(
            candidate_request("items", "relative/ws", 1, &list, &benchmark).err(),
            Some(CandidateValidation::Workspace)
        );
        let mut pinned = benchmark.clone();
        pinned.version = Some(3);
        // "/tmp/ws" is not absolute on Windows, so use a real path for the platform.
        let workspace = std::env::temp_dir().join("ws");
        let padded = format!(" {} ", workspace.display());
        let request = candidate_request("items", &padded, 7, &list, &pinned).unwrap();
        assert_eq!(request.workspace, workspace);
        assert_eq!(request.capacity_limit_bytes, 7);
        assert_eq!(request.benchmark.version, None);
        assert!(PathBuf::from(default_workspace()).is_absolute());
    }

    #[test]
    fn plan_rows_keep_unknown_operators_and_indent_by_depth() {
        let raw =
            "ProjectionExec: expr=[id]\n  ANNSubIndex: name=vector_idx, k=10\n    MysteryExec: x=1";
        let plan = parse_execution_plan(raw);
        let rows = plan_rows(&plan);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].operator, "ProjectionExec");
        assert!(rows[1].operator.starts_with("  "));
        assert!(rows[0].parsed);
        assert!(!rows[2].parsed);
        assert_eq!(plan.raw, raw, "the raw plan text is preserved");
    }

    #[test]
    fn spec_text_names_the_index_type() {
        assert_eq!(spec_text(&ivf(16).spec), "IVF_FLAT partitions=16 metric=L2");
        assert_eq!(spec_text(&IndexBuildSpec::BTree), "BTREE");
    }
}
