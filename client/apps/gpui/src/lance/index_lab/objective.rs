//! Tuning objective on the Results tab: the user states what to optimise
//! and the limit on the other axis, and the panel recommends one recorded
//! approximate configuration. The recommendation is drawn only from the
//! runs in the current report; see
//! `sqlly_services::index_lab::recommend_configuration`.

use sqlly_services::index_lab::{
    ObjectiveInputError, ObjectiveKind, ObjectiveRecommendation, RecommendationExclusion,
    RecommendationOutcome, TuningObjective, recommend_configuration,
};

use super::index_lab_model::nanos_to_ms;
use super::*;

const OBJECTIVE_KINDS: [ObjectiveKind; 2] = [
    ObjectiveKind::MaximizeRecallWithinP95Latency,
    ObjectiveKind::MinimizeP95LatencyWithRecallFloor,
];

/// What the objective controls hold: the chosen kind and the threshold as
/// typed, validated only when a recommendation is computed.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct ObjectiveForm {
    pub kind: ObjectiveKind,
    pub threshold: String,
}

impl Default for ObjectiveForm {
    fn default() -> Self {
        Self {
            kind: ObjectiveKind::MaximizeRecallWithinP95Latency,
            threshold: String::new(),
        }
    }
}

impl ObjectiveForm {
    pub fn evaluate(
        &self,
        report: &IndexLabReport,
    ) -> Result<ObjectiveRecommendation, ObjectiveInputError> {
        TuningObjective::parse(self.kind, &self.threshold)
            .map(|objective| recommend_configuration(report, objective))
    }
}

/// Excluded configurations grouped the way the summary line reports them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ExclusionSummary {
    pub configurations: usize,
    pub partial: usize,
    pub cancelled: usize,
    pub censored: usize,
    pub skipped: usize,
    pub unmeasured: usize,
}

impl ExclusionSummary {
    pub fn of(recommendation: &ObjectiveRecommendation) -> Self {
        let mut summary = Self::default();
        for excluded in &recommendation.excluded {
            match excluded.reason {
                RecommendationExclusion::ExactReference => continue,
                RecommendationExclusion::Partial => summary.partial += 1,
                RecommendationExclusion::Cancelled => summary.cancelled += 1,
                RecommendationExclusion::Censored => summary.censored += 1,
                RecommendationExclusion::SkippedUnsupported => summary.skipped += 1,
                RecommendationExclusion::RecallNotMeasured
                | RecommendationExclusion::P95NotMeasured => summary.unmeasured += 1,
            }
            summary.configurations += 1;
        }
        summary
    }
}

pub(super) fn objective_items() -> Vec<String> {
    OBJECTIVE_KINDS
        .iter()
        .map(|kind| crate::localization::text(objective_kind_key(*kind)).to_string())
        .collect()
}

/// Width of the Objective select, wide enough for its longest option in
/// the current language so the chosen label is never cut off. Estimated
/// at ~7 px per character (CJK counts double) plus the chevron and
/// padding, never narrower than the old fixed 320 px.
pub(super) fn objective_select_width(items: &[String]) -> f32 {
    let longest = items
        .iter()
        .map(|item| {
            item.chars()
                .map(|c| if c as u32 >= 0x2E80 { 2.0 } else { 1.0 })
                .sum::<f32>()
        })
        .fold(0.0_f32, f32::max);
    (longest * 7.0 + 48.0).clamp(320.0, 680.0)
}

pub(super) fn objective_at(index: usize) -> Option<ObjectiveKind> {
    OBJECTIVE_KINDS.get(index).copied()
}

pub(super) fn objective_index(kind: ObjectiveKind) -> usize {
    OBJECTIVE_KINDS
        .iter()
        .position(|candidate| *candidate == kind)
        .unwrap_or(0)
}

fn objective_kind_key(kind: ObjectiveKind) -> &'static str {
    match kind {
        ObjectiveKind::MaximizeRecallWithinP95Latency => {
            "lance.index_lab.objective_kind_max_recall"
        }
        ObjectiveKind::MinimizeP95LatencyWithRecallFloor => {
            "lance.index_lab.objective_kind_min_latency"
        }
    }
}

fn threshold_label_key(kind: ObjectiveKind) -> &'static str {
    match kind {
        ObjectiveKind::MaximizeRecallWithinP95Latency => {
            "lance.index_lab.objective_latency_limit_label"
        }
        ObjectiveKind::MinimizeP95LatencyWithRecallFloor => {
            "lance.index_lab.objective_recall_floor_label"
        }
    }
}

fn input_error_key(error: ObjectiveInputError) -> &'static str {
    match error {
        ObjectiveInputError::Empty => "lance.index_lab.objective_error_empty",
        ObjectiveInputError::NotANumber => "lance.index_lab.objective_error_number",
        ObjectiveInputError::LatencyNotPositive => "lance.index_lab.objective_error_latency",
        ObjectiveInputError::RecallOutOfRange => "lance.index_lab.objective_error_recall",
    }
}

fn constraint_text(objective: &TuningObjective) -> String {
    match objective.kind {
        ObjectiveKind::MaximizeRecallWithinP95Latency => crate::localization::format(
            "lance.index_lab.objective_constraint_latency",
            &[("limit", &objective.threshold.to_string())],
        )
        .to_string(),
        ObjectiveKind::MinimizeP95LatencyWithRecallFloor => crate::localization::format(
            "lance.index_lab.objective_constraint_recall",
            &[("floor", &objective.threshold.to_string())],
        )
        .to_string(),
    }
}

fn frontier_text(dominated_by: &[String]) -> String {
    if dominated_by.is_empty() {
        crate::localization::text("lance.index_lab.objective_on_frontier").to_string()
    } else {
        crate::localization::format(
            "lance.index_lab.objective_dominated",
            &[("configurations", &configuration_labels(dominated_by))],
        )
        .to_string()
    }
}

pub(super) fn objective_grid(
    recommendation: &ObjectiveRecommendation,
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    if recommendation.candidates.is_empty() {
        return None;
    }
    let chosen = recommendation
        .chosen()
        .map(|candidate| candidate.configuration_id.clone());
    let columns = vec![
        column("lance.index_lab.objective_config_column", "Utf8"),
        column("lance.index_lab.objective_choice_column", "Utf8"),
        column("lance.index_lab.objective_meets_column", "Utf8"),
        column("lance.index_lab.objective_recall_column", "Float64"),
        column("lance.index_lab.objective_p95_column", "Float64"),
        column("lance.index_lab.objective_samples_column", "UInt64"),
        column("lance.index_lab.objective_frontier_column", "Utf8"),
    ];
    let rows = recommendation
        .candidates
        .iter()
        .map(|candidate| {
            let choice = if chosen.as_ref() == Some(&candidate.configuration_id) {
                crate::localization::text("lance.index_lab.objective_choice_recommended")
                    .to_string()
            } else {
                String::new()
            };
            let meets = if candidate.meets_objective {
                crate::localization::text("lance.index_lab.objective_meets_yes")
            } else {
                crate::localization::text("lance.index_lab.objective_meets_no")
            };
            vec![
                CellValue::String(configuration_label(&candidate.configuration_id)),
                CellValue::String(choice),
                CellValue::String(meets.to_string()),
                CellValue::F64(candidate.recall_at_k),
                CellValue::F64(nanos_to_ms(candidate.p95_nanos)),
                CellValue::I64(candidate.measured_sample_count as i64),
                CellValue::String(frontier_text(&candidate.dominated_by)),
            ]
        })
        .collect();
    let grid = build_result_grid(&ToolQuerySet { columns, rows }, cx)?;
    crate::lance::view_support::decimal_columns(&grid, &[3], RECALL_DECIMALS, cx);
    crate::lance::view_support::decimal_columns(&grid, &[4], MILLISECOND_DECIMALS, cx);
    Some(grid)
}

impl IndexLabView {
    /// Recomputes the recommendation from the current report and the typed
    /// objective. Cheap: a report holds at most `MAX_CONFIGURATIONS` rows.
    pub(super) fn refresh_objective(&mut self, cx: &mut App) {
        self.objective = self
            .report
            .as_ref()
            .map(|report| self.objective_form.evaluate(report));
        self.objective_grid = match &self.objective {
            Some(Ok(recommendation)) => objective_grid(recommendation, cx),
            _ => None,
        };
    }

    pub(super) fn render_objective(&self, cx: &App) -> AnyElement {
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(4.0)))
            .child(section_label("lance.index_lab.objective_label"))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_end()
                    .gap(px(Theme::scaled(8.0)))
                    .child(field(
                        "lance.index_lab.objective_kind_label",
                        Select::new(&self.objective_select)
                            .w(px(Theme::scaled(
                                objective_select_width(&objective_items()),
                            )))
                            .into_any_element(),
                    ))
                    .child(field(
                        threshold_label_key(self.objective_form.kind),
                        Input::new(&self.objective_input)
                            .w(px(Theme::scaled(120.0)))
                            .into_any_element(),
                    )),
            );
        let recommendation = match &self.objective {
            None => return body.into_any_element(),
            Some(Err(ObjectiveInputError::Empty)) => {
                return body
                    .child(note_text(input_error_key(ObjectiveInputError::Empty)))
                    .into_any_element();
            }
            Some(Err(error)) => {
                return body
                    .child(error_text(
                        crate::localization::text(input_error_key(*error)).to_string(),
                    ))
                    .into_any_element();
            }
            Some(Ok(recommendation)) => recommendation,
        };
        body = body.child(note(constraint_text(&recommendation.objective)));
        body = body.child(match &recommendation.outcome {
            RecommendationOutcome::Recommended { .. } => {
                let chosen = recommendation
                    .chosen()
                    .expect("a recommended configuration is a candidate");
                div()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(crate::localization::format(
                        "lance.index_lab.objective_recommended",
                        &[
                            (
                                "configuration",
                                &configuration_label(&chosen.configuration_id),
                            ),
                            (
                                "recall",
                                &crate::localization::decimal(
                                    chosen.recall_at_k,
                                    super::grids::RECALL_DECIMALS,
                                ),
                            ),
                            (
                                "p95",
                                &crate::lance::view_support::ms_text(nanos_to_ms(chosen.p95_nanos)),
                            ),
                            (
                                "samples",
                                &crate::localization::count(chosen.measured_sample_count),
                            ),
                        ],
                    ))
                    .into_any_element()
            }
            RecommendationOutcome::NoConfigurationMeetsObjective => {
                warning_text(crate::localization::format(
                    "lance.index_lab.objective_none_meets",
                    &[(
                        "count",
                        &crate::localization::count(recommendation.candidates.len()),
                    )],
                ))
            }
            RecommendationOutcome::NoEligibleRuns => warning_text(
                crate::localization::text("lance.index_lab.objective_no_runs").to_string(),
            ),
        });
        let summary = ExclusionSummary::of(recommendation);
        let queries = recommendation.excluded_queries;
        if summary.configurations > 0 || queries.total() > 0 {
            body = body.child(note(crate::localization::format(
                "lance.index_lab.objective_excluded",
                &[
                    (
                        "configurations",
                        &crate::localization::count(summary.configurations),
                    ),
                    ("partial", &crate::localization::count(summary.partial)),
                    ("cancelled", &crate::localization::count(summary.cancelled)),
                    ("censored", &crate::localization::count(summary.censored)),
                    ("skipped", &crate::localization::count(summary.skipped)),
                    (
                        "unmeasured",
                        &crate::localization::count(summary.unmeasured),
                    ),
                    (
                        "failed_queries",
                        &crate::localization::count(queries.failed),
                    ),
                    (
                        "cancelled_queries",
                        &crate::localization::count(queries.cancelled),
                    ),
                    (
                        "censored_queries",
                        &crate::localization::count(queries.censored),
                    ),
                    (
                        "skipped_queries",
                        &crate::localization::count(queries.skipped_unsupported),
                    ),
                ],
            )));
        }
        body = body.child(note_text("lance.index_lab.objective_basis"));
        if self.objective_grid.is_some() {
            body = body.child(resizable_pane(
                "lance.index_lab.objective_grid_label",
                self.objective_grid.as_ref(),
                "lance.index_lab.objective_no_candidates",
                150.0,
                cx,
            ));
        }
        body.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use sqlly_services::index_lab::ConfigurationOutcome;

    use super::super::index_lab_model::tests::report;
    use super::*;

    fn form(kind: ObjectiveKind, threshold: &str) -> ObjectiveForm {
        ObjectiveForm {
            kind,
            threshold: threshold.into(),
        }
    }

    #[test]
    fn objective_select_rows_round_trip() {
        for kind in OBJECTIVE_KINDS {
            assert_eq!(objective_at(objective_index(kind)), Some(kind));
        }
        assert_eq!(objective_at(OBJECTIVE_KINDS.len()), None);
        assert_eq!(ObjectiveForm::default().threshold, "");
    }

    #[test]
    fn objective_select_fits_the_longest_option() {
        let english = vec![
            "Maximize recall@K with p95 latency at or below a limit".to_string(),
            "Minimize p95 latency with recall@K at or above a floor".to_string(),
        ];
        // 54 characters: wider than the old 320 px that clipped it.
        assert!(objective_select_width(&english) >= 54.0 * 7.0);
        let french = vec![
            "Maximiser le recall@K avec une latence p95 inférieure ou égale à une limite"
                .to_string(),
        ];
        assert!(objective_select_width(&french) > objective_select_width(&english));
        assert_eq!(objective_select_width(&["Short".to_string()]), 320.0);
        // CJK characters count double: 15 of them plus 14 others.
        let cjk = vec!["p95 レイテンシが上限以下で recall@K を最大化".to_string()];
        assert_eq!(
            objective_select_width(&cjk),
            (15.0 * 2.0 + 14.0) * 7.0 + 48.0
        );
    }

    #[test]
    fn form_reports_bad_thresholds_before_recommending() {
        let report = report([1.0, 0.9, 0.6], [9.0, 2.0, 1.0]);
        let latency = ObjectiveKind::MaximizeRecallWithinP95Latency;
        let recall = ObjectiveKind::MinimizeP95LatencyWithRecallFloor;
        assert_eq!(
            form(latency, "").evaluate(&report),
            Err(ObjectiveInputError::Empty)
        );
        assert_eq!(
            form(latency, "abc").evaluate(&report),
            Err(ObjectiveInputError::NotANumber)
        );
        assert_eq!(
            form(latency, "-1").evaluate(&report),
            Err(ObjectiveInputError::LatencyNotPositive)
        );
        assert_eq!(
            form(recall, "150%").evaluate(&report),
            Err(ObjectiveInputError::RecallOutOfRange)
        );
    }

    #[test]
    fn form_recommends_from_the_recorded_report() {
        // The fixture records p95 as twice the given latency: ann_current
        // 0.9 recall at 4 ms, ann_nprobes_1 0.6 recall at 2 ms.
        let report = report([1.0, 0.9, 0.6], [9.0, 2.0, 1.0]);
        let latency = ObjectiveKind::MaximizeRecallWithinP95Latency;
        let chosen = |threshold: &str| {
            form(latency, threshold)
                .evaluate(&report)
                .unwrap()
                .chosen()
                .map(|candidate| candidate.configuration_id.clone())
        };
        assert_eq!(chosen("4").as_deref(), Some("ann_current"));
        assert_eq!(chosen("3").as_deref(), Some("ann_nprobes_1"));
        let none = form(latency, "1").evaluate(&report).unwrap();
        assert_eq!(
            none.outcome,
            RecommendationOutcome::NoConfigurationMeetsObjective
        );
        let floor = form(ObjectiveKind::MinimizeP95LatencyWithRecallFloor, "85%")
            .evaluate(&report)
            .unwrap();
        assert_eq!(
            floor
                .chosen()
                .map(|candidate| candidate.configuration_id.as_str()),
            Some("ann_current")
        );
    }

    #[test]
    fn exclusion_summary_skips_the_exact_lane_and_groups_unmeasured_runs() {
        let mut report = report([1.0, 0.9, 0.6], [9.0, 2.0, 1.0]);
        report.configurations[1].outcome = ConfigurationOutcome::Censored;
        report.configurations[1].counts.censored = 4;
        report.configurations[2].counts.quality_excluded = 1;
        let recommendation = form(ObjectiveKind::MaximizeRecallWithinP95Latency, "50")
            .evaluate(&report)
            .unwrap();
        assert_eq!(
            recommendation.outcome,
            RecommendationOutcome::NoEligibleRuns
        );
        assert_eq!(
            ExclusionSummary::of(&recommendation),
            ExclusionSummary {
                configurations: 2,
                censored: 1,
                unmeasured: 1,
                ..ExclusionSummary::default()
            }
        );
        assert_eq!(recommendation.excluded_queries.censored, 4);
    }
}
