//! The index and evaluate stages of the target step: which index the run
//! builds, and which regression suite file it runs on the written table.

use super::evaluate::{
    MEAN_HIT, MEAN_RECALL, QUERIES_RUN, QUERIES_SKIPPED, REQUIRED_MET, REQUIRED_TOTAL,
};
use super::model::IndexChoice;
use super::render::{field_button, row, slotted};
use super::*;

impl IngestionLabView {
    pub(super) fn render_stages(&self, busy: bool, cx: &mut Context<Self>) -> AnyElement {
        let mut index_row = row().child(self.select_field(
            "lance.ingestion.index_label",
            &self.selects.index,
            busy,
        ));
        if self.draft.index == IndexChoice::VectorIvfFlat {
            index_row = index_row.child(self.input_field(DraftField::IndexPartitions));
        }
        let mut pane = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .child(index_row)
            .child(note_text("lance.ingestion.index_note"))
            .child(
                row()
                    .child(self.input_field(DraftField::SuitePath))
                    .child(slotted(
                        field_button(
                            "ingest-browse-suite",
                            "lance.ingestion.browse_suite_button",
                            busy,
                        )
                        .on_click(
                            cx.listener(|this, _, _, cx| this.browse(DraftField::SuitePath, cx)),
                        ),
                    ))
                    .child(self.select_field(
                        "lance.ingestion.judgment_label",
                        &self.selects.judgment,
                        busy,
                    )),
            )
            .child(note_text("lance.ingestion.evaluate_note"));
        if let Some(outcome) = self.run.as_ref().and_then(|run| run.evaluation.as_ref()) {
            let metric = |name: &str| outcome.metrics.get(name).copied();
            let count = |name: &str| metric(name).map_or(0, |value| value as u64).to_string();
            let mean = |name: &str| {
                metric(name).map_or_else(
                    || crate::localization::text("lance.ingestion.metric_not_available"),
                    |value| format!("{value:.3}"),
                )
            };
            let line = crate::localization::format(
                "lance.ingestion.evaluation_result",
                &[
                    ("met", count(REQUIRED_MET)),
                    ("required", count(REQUIRED_TOTAL)),
                    ("queries", count(QUERIES_RUN)),
                    ("skipped", count(QUERIES_SKIPPED)),
                    ("recall", mean(MEAN_RECALL)),
                    ("hit", mean(MEAN_HIT)),
                ],
            );
            pane = pane.child(if outcome.passed {
                note(line)
            } else {
                warning_text(line)
            });
            pane = pane.child(note(crate::localization::text(if outcome.passed {
                "lance.ingestion.evaluation_passed"
            } else {
                "lance.ingestion.evaluation_failed"
            })));
        }
        pane.into_any_element()
    }
}
