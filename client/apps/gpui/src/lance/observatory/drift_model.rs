//! Pure state for the Observatory's retrieval-drift signal and the vector
//! layout rows: which columns can be profiled (typed fixed-size lists and
//! variable-length Float32 arrays), the drift form, and the statistic rows
//! the grids show. Nothing here touches GPUI.

use sqlly_retrieval::{EvaluationSuite, JudgedQuery};
use sqlly_services::embedding_lab::{
    FixedSizeDimensionCheck, MAX_DRIFT_ANCHORS, MAX_DRIFT_K, RetrievalDriftReport,
    RetrievalDriftRequest, RetrievalDriftSide, Uncertainty, VariableLengthDimensionCheck,
    VectorLayoutProfile, VectorStorageKind,
};

use crate::lance::lab_backend::LabSchema;

/// A column the Observatory can profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VectorChoice {
    pub path: String,
    /// `Some` for a typed fixed-size list; `None` for a variable-length
    /// array, which needs the expected dimension from the user.
    pub dimensions: Option<usize>,
}

/// Whether an Arrow type name (as `DataType`'s `Display` writes it) is a
/// variable-length list of Float32.
pub fn is_variable_float_list(data_type: &str) -> bool {
    let Some(inner) = data_type
        .strip_prefix("List(")
        .or_else(|| data_type.strip_prefix("LargeList("))
    else {
        return false;
    };
    let inner = inner.strip_prefix("non-null ").unwrap_or(inner);
    inner
        .strip_prefix("Float32")
        .is_some_and(|rest| rest.starts_with(')') || rest.starts_with(','))
}

/// Fixed-size vector columns first (schema order), then variable-length
/// Float32 arrays.
pub fn vector_choices(schema: &LabSchema) -> Vec<VectorChoice> {
    let mut choices: Vec<VectorChoice> = schema
        .vector_columns
        .iter()
        .map(|column| VectorChoice {
            path: column.path.clone(),
            dimensions: Some(column.dimensions),
        })
        .collect();
    choices.extend(
        schema
            .columns
            .iter()
            .filter(|column| is_variable_float_list(&column.data_type))
            .map(|column| VectorChoice {
                path: column.name.clone(),
                dimensions: None,
            }),
    );
    choices
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriftValidation {
    ProfileColumns,
    CandidateColumn,
    K,
    Anchors,
    Seed,
    SameSide,
}

/// A judged suite loaded from a file; only its queries are used.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadedSuite {
    pub name: String,
    pub queries: Vec<JudgedQuery>,
}

impl LoadedSuite {
    pub fn from_json(json: &str) -> Result<Self, String> {
        let suite: EvaluationSuite = serde_json::from_str(json).map_err(|e| e.to_string())?;
        suite.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            name: suite.name,
            queries: suite.queries,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct DriftForm {
    /// `None` compares against the baseline's own version (useful with a
    /// different candidate column).
    pub candidate_version: Option<u64>,
    pub candidate_column: Option<String>,
    pub k: String,
    pub anchors: String,
    pub seed: String,
    pub suite: Option<LoadedSuite>,
}

impl Default for DriftForm {
    fn default() -> Self {
        Self {
            candidate_version: None,
            candidate_column: None,
            k: "10".into(),
            anchors: "64".into(),
            seed: "42".into(),
            suite: None,
        }
    }
}

impl DriftForm {
    /// Keeps the candidate column only if the schema still has it.
    pub fn set_choices(&mut self, choices: &[VectorChoice]) {
        if self
            .candidate_column
            .as_ref()
            .is_some_and(|selected| !choices.iter().any(|choice| &choice.path == selected))
        {
            self.candidate_column = None;
        }
    }

    /// The baseline is the profile's column and version; the candidate is a
    /// version and/or column picked here.
    #[allow(clippy::too_many_arguments)]
    pub fn request(
        &self,
        table: &str,
        baseline_version: Option<u64>,
        resolved_version: u64,
        vector_column: Option<&str>,
        id_column: Option<&str>,
        row_budget: usize,
    ) -> Result<RetrievalDriftRequest, DriftValidation> {
        let (Some(vector_column), Some(id_column)) = (vector_column, id_column) else {
            return Err(DriftValidation::ProfileColumns);
        };
        let candidate_column = self
            .candidate_column
            .clone()
            .unwrap_or_else(|| vector_column.to_owned());
        if candidate_column == id_column {
            return Err(DriftValidation::CandidateColumn);
        }
        let k = crate::lance::view_support::parse_bounded_usize(&self.k, 1, MAX_DRIFT_K)
            .ok_or(DriftValidation::K)?;
        let anchors =
            crate::lance::view_support::parse_bounded_usize(&self.anchors, 1, MAX_DRIFT_ANCHORS)
                .ok_or(DriftValidation::Anchors)?;
        let seed = crate::lance::view_support::parse_bounded_u64(&self.seed, 0, u64::MAX)
            .ok_or(DriftValidation::Seed)?;
        let baseline = baseline_version.unwrap_or(resolved_version);
        let candidate_version = self.candidate_version.unwrap_or(baseline);
        if candidate_version == baseline && candidate_column == vector_column {
            return Err(DriftValidation::SameSide);
        }
        let mut request = RetrievalDriftRequest::new(
            table,
            id_column,
            RetrievalDriftSide {
                version: Some(baseline),
                vector_column: vector_column.to_owned(),
            },
            RetrievalDriftSide {
                version: Some(candidate_version),
                vector_column: candidate_column,
            },
        );
        request.k = k;
        request.anchor_count = anchors;
        request.seed = seed;
        request.row_budget = row_budget;
        request.judged_queries = self
            .suite
            .as_ref()
            .map(|suite| suite.queries.clone())
            .unwrap_or_default();
        Ok(request)
    }
}

/// Statistic rows as (localization key, value).
pub type StatRows = Vec<(&'static str, String)>;

pub fn storage_key(storage: VectorStorageKind) -> &'static str {
    match storage {
        VectorStorageKind::FixedSizeList => "lance.observatory.storage_fixed",
        VectorStorageKind::VariableList => "lance.observatory.storage_variable",
        VectorStorageKind::LargeVariableList => "lance.observatory.storage_large_variable",
        VectorStorageKind::Unsupported => "lance.observatory.storage_unsupported",
    }
}

pub fn fixed_size_rows(check: &FixedSizeDimensionCheck) -> StatRows {
    vec![
        (
            "lance.observatory.layout_schema_dimensions",
            check
                .schema_dimensions
                .map(|d| d.to_string())
                .unwrap_or_default(),
        ),
        (
            "lance.observatory.layout_rows_checked",
            crate::lance::view_support::grid_count(check.rows_checked),
        ),
        (
            "lance.observatory.layout_mismatches",
            crate::lance::view_support::grid_count(check.dimension_mismatches),
        ),
    ]
}

pub fn variable_length_rows(check: &VariableLengthDimensionCheck) -> StatRows {
    let lengths = check
        .length_counts
        .iter()
        .map(|(length, count)| {
            format!(
                "{length}: {}",
                crate::lance::view_support::grid_count(count)
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let optional = |value: Option<usize>| {
        value
            .map(crate::lance::view_support::grid_count)
            .unwrap_or_default()
    };
    vec![
        (
            "lance.observatory.layout_rows_checked",
            crate::lance::view_support::grid_count(check.rows_checked),
        ),
        (
            "lance.observatory.layout_mismatches",
            crate::lance::view_support::grid_count(check.dimension_mismatches),
        ),
        (
            "lance.observatory.layout_empty_arrays",
            crate::lance::view_support::grid_count(check.empty_arrays),
        ),
        (
            "lance.observatory.layout_min_length",
            optional(check.min_length),
        ),
        (
            "lance.observatory.layout_max_length",
            optional(check.max_length),
        ),
        ("lance.observatory.layout_length_counts", lengths),
        (
            "lance.observatory.layout_other_lengths",
            crate::lance::view_support::grid_count(check.other_length_rows),
        ),
    ]
}

/// Which layout sections apply; a column has one storage type, so the
/// other section reads "not applicable" rather than zero.
pub fn layout_sections(layout: &VectorLayoutProfile) -> (Option<StatRows>, Option<StatRows>) {
    (
        layout.fixed_size.as_ref().map(fixed_size_rows),
        layout.variable_length.as_ref().map(variable_length_rows),
    )
}

/// `0.8125 [0.7400, 0.8850]`, or the bare value when no interval exists.
pub fn value_with_interval(value: Option<f64>, interval: &Uncertainty) -> String {
    use crate::lance::view_support::grid_decimal as decimal;
    let Some(value) = value else {
        return String::new();
    };
    match (interval.lower, interval.upper) {
        (Some(lower), Some(upper)) => format!(
            "{} [{} – {}]",
            decimal(value, 4),
            decimal(lower, 4),
            decimal(upper, 4)
        ),
        _ => decimal(value, 4),
    }
}

pub fn drift_summary_rows(report: &RetrievalDriftReport) -> StatRows {
    let side = |version: u64, column: &str| format!("v{version} · {column}");
    vec![
        (
            "lance.observatory.signal_baseline",
            side(report.baseline.version, &report.baseline.vector_column),
        ),
        (
            "lance.observatory.signal_candidate",
            side(report.candidate.version, &report.candidate.vector_column),
        ),
        (
            "lance.observatory.signal_recall",
            value_with_interval(report.recall_at_k.mean, &report.recall_at_k.interval),
        ),
        (
            "lance.observatory.signal_ndcg",
            value_with_interval(report.ndcg_at_k.mean, &report.ndcg_at_k.interval),
        ),
        (
            "lance.observatory.signal_k",
            format!("{} / {}", report.effective_k, report.request.k),
        ),
        (
            "lance.observatory.signal_anchors",
            crate::lance::view_support::grid_count(report.anchors.len()),
        ),
        (
            "lance.observatory.signal_corpus",
            crate::lance::view_support::grid_count(report.corpus_size),
        ),
        (
            "lance.observatory.signal_seed",
            report.request.seed.to_string(),
        ),
        (
            "lance.observatory.signal_one_sided",
            crate::lance::view_support::grid_count(
                report.baseline_only_ids + report.candidate_only_ids,
            ),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use sqlly_core::ResultColumn;
    use sqlly_services::embedding_lab::IntervalMethod;

    use super::*;
    use crate::lance::view_model::SearchVectorColumn;

    fn schema() -> LabSchema {
        let column = |name: &str, data_type: &str| ResultColumn {
            name: name.into(),
            data_type: data_type.into(),
            nullable: true,
        };
        LabSchema {
            resolved_version: 5,
            columns: vec![
                column("id", "Utf8"),
                column("vector", "FixedSizeList(4 x non-null Float32)"),
                column("raw", "List(Float32)"),
                column("tags", "List(Utf8)"),
                column("big", "LargeList(non-null Float32, field: 'v')"),
            ],
            vector_columns: vec![SearchVectorColumn {
                path: "vector".into(),
                dimensions: 4,
            }],
            id_columns: vec!["id".into()],
            text_columns: vec!["id".into()],
            binary_columns: vec![],
            scalar_columns: vec!["id".into()],
        }
    }

    #[test]
    fn variable_float_lists_are_recognised_from_type_names() {
        assert!(is_variable_float_list("List(Float32)"));
        assert!(is_variable_float_list("List(non-null Float32, field: 'x')"));
        assert!(is_variable_float_list("LargeList(Float32)"));
        assert!(!is_variable_float_list("List(Float64)"));
        assert!(!is_variable_float_list("List(Float32Thing)"));
        assert!(!is_variable_float_list("FixedSizeList(4 x Float32)"));
    }

    #[test]
    fn vector_choices_list_fixed_then_variable_columns() {
        let choices = vector_choices(&schema());
        assert_eq!(
            choices,
            vec![
                VectorChoice {
                    path: "vector".into(),
                    dimensions: Some(4)
                },
                VectorChoice {
                    path: "raw".into(),
                    dimensions: None
                },
                VectorChoice {
                    path: "big".into(),
                    dimensions: None
                },
            ]
        );
    }

    #[test]
    fn drift_form_builds_a_pinned_request_and_rejects_comparing_a_side_with_itself() {
        let mut form = DriftForm::default();
        let build = |form: &DriftForm| form.request("t", None, 5, Some("vector"), Some("id"), 1000);
        assert_eq!(build(&form), Err(DriftValidation::SameSide));
        form.candidate_version = Some(3);
        let request = build(&form).unwrap();
        assert_eq!(request.baseline.version, Some(5));
        assert_eq!(request.candidate.version, Some(3));
        assert_eq!(request.candidate.vector_column, "vector");
        assert_eq!(
            (request.k, request.anchor_count, request.seed),
            (10, 64, 42)
        );
        assert_eq!(request.row_budget, 1000);

        form.candidate_version = None;
        form.candidate_column = Some("raw".into());
        let request = build(&form).unwrap();
        assert_eq!(request.candidate.version, Some(5));
        assert_eq!(request.candidate.vector_column, "raw");

        form.candidate_column = Some("id".into());
        assert_eq!(build(&form), Err(DriftValidation::CandidateColumn));
        form.candidate_column = None;
        form.candidate_version = Some(3);
        for (field, value, error) in [
            ("k", "0", DriftValidation::K),
            ("anchors", "100000", DriftValidation::Anchors),
            ("seed", "-1", DriftValidation::Seed),
        ] {
            let mut bad = form.clone();
            match field {
                "k" => bad.k = value.into(),
                "anchors" => bad.anchors = value.into(),
                _ => bad.seed = value.into(),
            }
            assert_eq!(build(&bad), Err(error));
        }
        assert_eq!(
            form.request("t", None, 5, None, Some("id"), 10),
            Err(DriftValidation::ProfileColumns)
        );
    }

    #[test]
    fn set_choices_drops_a_vanished_candidate_column() {
        let mut form = DriftForm {
            candidate_column: Some("gone".into()),
            ..DriftForm::default()
        };
        form.set_choices(&vector_choices(&schema()));
        assert_eq!(form.candidate_column, None);
    }

    #[test]
    fn suites_load_from_json_and_reject_garbage() {
        assert!(LoadedSuite::from_json("{").is_err());
        let suite = EvaluationSuite::new(
            sqlly_retrieval::SuiteId::new("s"),
            "Smoke",
            vec![JudgedQuery::new(
                sqlly_retrieval::QueryId::new("q"),
                sqlly_retrieval::DatasetId::new("t"),
                sqlly_retrieval::SearchInput::SimilarToRow("a".into()),
                5,
            )],
        );
        let loaded = LoadedSuite::from_json(&serde_json::to_string(&suite).unwrap()).unwrap();
        assert_eq!(loaded.name, "Smoke");
        assert_eq!(loaded.queries.len(), 1);
        let empty = EvaluationSuite::new(sqlly_retrieval::SuiteId::new("s"), "Empty", vec![]);
        assert!(LoadedSuite::from_json(&serde_json::to_string(&empty).unwrap()).is_err());
    }

    #[test]
    fn layout_sections_are_separate_and_list_lengths() {
        let layout = VectorLayoutProfile {
            storage: VectorStorageKind::VariableList,
            expected_dimensions: 3,
            expected_from_schema: false,
            fixed_size: None,
            variable_length: Some(VariableLengthDimensionCheck {
                rows_checked: 5,
                dimension_mismatches: 2,
                empty_arrays: 1,
                min_length: Some(0),
                max_length: Some(3),
                length_counts: BTreeMap::from([(0, 1), (2, 1), (3, 3)]),
                other_length_rows: 0,
            }),
        };
        let (fixed, variable) = layout_sections(&layout);
        assert!(fixed.is_none());
        let variable = variable.unwrap();
        assert!(variable.contains(&("lance.observatory.layout_empty_arrays", "1".into())));
        assert!(variable.contains(&(
            "lance.observatory.layout_length_counts",
            "0: 1, 2: 1, 3: 3".into()
        )));
        let fixed = fixed_size_rows(&FixedSizeDimensionCheck {
            schema_dimensions: Some(4),
            rows_checked: 10,
            dimension_mismatches: 0,
        });
        assert_eq!(
            fixed[0],
            ("lance.observatory.layout_schema_dimensions", "4".into())
        );
        assert_eq!(
            storage_key(layout.storage),
            "lance.observatory.storage_variable"
        );
    }

    #[test]
    fn values_show_intervals_only_when_they_exist() {
        let english = crate::localization::test_language(sqlly_i18n::Language::English);
        let mut interval = Uncertainty {
            method: IntervalMethod::NormalApproximation,
            confidence: 0.95,
            lower: Some(0.7),
            upper: Some(0.9),
            sample_size: 64,
        };
        assert_eq!(
            value_with_interval(Some(0.8), &interval),
            "0.8000 [0.7000 – 0.9000]"
        );
        let check = FixedSizeDimensionCheck {
            schema_dimensions: Some(384),
            rows_checked: 5120,
            dimension_mismatches: 0,
        };
        let english_rows = fixed_size_rows(&check);
        drop(english);
        {
            // Grid cells follow the results grid's number format, not the
            // UI language.
            let _german = crate::localization::test_language(sqlly_i18n::Language::German);
            assert_eq!(
                value_with_interval(Some(0.8), &interval),
                "0.8000 [0.7000 – 0.9000]"
            );
            assert_eq!(fixed_size_rows(&check), english_rows);
        }
        let _english = crate::localization::test_language(sqlly_i18n::Language::English);
        interval.lower = None;
        assert_eq!(value_with_interval(Some(0.8), &interval), "0.8000");
        assert_eq!(value_with_interval(None, &interval), "");
    }
}
