//! The neighbors and review tabs.

use super::*;
use crate::lance::view_support::{DisabledWhy as _, reason};
use crate::lance::view_support::{VerdictTone, disclosure_toggle, verdict_line};

impl MediaExplorerView {
    pub(super) fn anchor_summary(&self) -> AnyElement {
        let Some(anchor_id) = self.anchor_id.clone() else {
            return empty_text("lance.media.no_anchor");
        };
        let anchor = self.gallery.as_deref().and_then(|gallery| {
            self.gallery_index_by_id
                .get(&anchor_id)
                .and_then(|&index| gallery.items.get(index))
                .map(|item| cards(std::slice::from_ref(item), gallery).pop())
        });
        let Some(anchor) = anchor.flatten() else {
            return empty_text("lance.media.no_anchor");
        };
        let edge = Theme::scaled(THUMBNAIL_EDGE as f32);
        let media: AnyElement = match self.thumbnails.get(&anchor_id) {
            Some(image) => {
                let (width, height) = self
                    .thumbnail_sizes
                    .get(&anchor_id)
                    .copied()
                    .unwrap_or((THUMBNAIL_EDGE, THUMBNAIL_EDGE));
                let (width, height) = fit_inside(width, height, edge, edge);
                img(image.clone())
                    .w(px(width))
                    .h(px(height))
                    .into_any_element()
            }
            None => super::cards::media_placeholder(&anchor, self.decoded.contains(&anchor_id)),
        };
        let media = div()
            .size(px(edge))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .overflow_hidden()
            .rounded(px(Theme::scaled(4.0)))
            .bg(Theme::bg())
            .child(media);
        let label = anchor
            .label
            .clone()
            .unwrap_or_else(|| text("lance.media.unlabeled"));
        div()
            .flex()
            .flex_row()
            .gap(px(Theme::scaled(12.0)))
            .items_center()
            .p(px(Theme::scaled(8.0)))
            .border_1()
            .border_color(Theme::border())
            .rounded(px(Theme::scaled(6.0)))
            .bg(Theme::panel_bg())
            .child(media)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(Theme::scaled(2.0)))
                    .child(crate::localization::format(
                        "lance.media.anchor_id",
                        &[("id", &anchor.id)],
                    ))
                    .child(crate::localization::format(
                        "lance.media.anchor_label",
                        &[("label", &label)],
                    ))
                    .child(card_line(
                        text(status_key(&anchor.status)),
                        status_color(&anchor.status),
                    )),
            )
            .into_any_element()
    }

    pub(super) fn render_neighbors(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let mut body = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)));
        body = body.child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(Theme::scaled(8.0)))
                .child(
                    Button::new("media-back-to-gallery")
                        .label(text("lance.media.back_to_gallery_button"))
                        .on_click(cx.listener(|this, _, _, cx| this.back_to_gallery(cx))),
                )
                .child(
                    Button::new("media-re-anchor")
                        .disabled_why(reason(
                            self.neighbor_grid.is_none(),
                            "lance.disabled_reason.media_needs_neighbors",
                        ))
                        .label(text("lance.media.re_anchor_button"))
                        .on_click(
                            cx.listener(|this, _, _, cx| this.anchor_on_selected_neighbor(cx)),
                        ),
                ),
        );
        if self.anchor_id.is_none() {
            return body
                .child(empty_text("lance.media.no_anchor_hint"))
                .into_any_element();
        }
        body = body.child(self.anchor_summary());
        // The colour key on one wrapping line, not a stack of four.
        body = body.child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_x(px(Theme::scaled(12.0)))
                .gap_y(px(Theme::scaled(2.0)))
                .text_size(px(Theme::font_size_ratio(0.8)))
                .child(
                    div()
                        .text_color(Theme::text_dim())
                        .child(text("lance.media.relations_label")),
                )
                .children(
                    [
                        SimilarityRelation::SelfItem,
                        SimilarityRelation::ExactByteDuplicate,
                        SimilarityRelation::NearDuplicateCandidate,
                        SimilarityRelation::Neighbor,
                    ]
                    .map(|relation| {
                        div()
                            .text_color(relation_color(&relation))
                            .child(text(relation_key(&relation)))
                    }),
                ),
        );
        body = body.child(note_text("lance.media.neighbor_note"));
        let grid = self.neighbor_grid.clone();
        body.child(resizable_pane(
            "lance.media.neighbors_label",
            grid.as_ref(),
            "lance.media.no_neighbors",
            260.0,
            cx,
        ))
        .into_any_element()
    }

    pub(super) fn render_review(&mut self, cx: &mut Context<Self>) -> AnyElement {
        // The answer first, inside the padded body so it lines up with
        // the queue that backs it up.
        let verdict = review_verdict(self.gallery.as_deref());
        let mut body = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)))
            .child(verdict_line(
                review_verdict_text(verdict),
                review_verdict_tone(verdict),
            ));
        let count = self
            .gallery
            .as_ref()
            .map(|gallery| review_rows(gallery, self.similarity.as_ref()).len())
            .unwrap_or(0);
        // The verdict carries the counts and the grid lists the entries;
        // what the queue contains stays behind one disclosure.
        body = body.child(disclosure_toggle(
            "media-review-about",
            "lance.media.review_about_toggle",
            self.review_about_open,
            cx.listener(|this, _, _, cx| {
                this.review_about_open = !this.review_about_open;
                cx.notify();
            }),
        ));
        if self.review_about_open {
            body = body.child(note_text("lance.media.review_note"));
        }
        // As tall as its rows (two entries take two rows, not a 280-point
        // box), at most 280 points before it scrolls.
        let grid = self.review_grid.clone();
        body = body.child(crate::lance::view_support::sized_grid_pane(
            "lance.media.review_label",
            grid.as_ref(),
            "lance.media.no_review",
            280.0,
            cx,
        ));
        let body = body
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(Theme::scaled(8.0)))
                    .child(
                        // Secondary: Preview correction is this screen's step.
                        Button::new("media-export-review")
                            .disabled_why(
                                reason(
                                    self.gallery.is_none(),
                                    "lance.disabled_reason.media_needs_gallery",
                                )
                                .or_else(|| {
                                    reason(
                                        count == 0,
                                        "lance.disabled_reason.media_nothing_to_review",
                                    )
                                }),
                            )
                            .label(text("lance.media.export_manifest_button"))
                            .on_click(cx.listener(|this, _, _, cx| this.export_review(cx))),
                    )
                    .child(
                        Button::new("media-import-filter")
                            .label(text("lance.media.import_filter_button"))
                            .on_click(cx.listener(|this, _, _, cx| this.import_filter(cx))),
                    )
                    .child(note_text("lance.media.manifest_note")),
            )
            .child(self.render_label_correction(cx))
            .child(self.render_filter_export(cx));
        // The answer first, above the scrolling queue that backs it up.
        body.into_any_element()
    }
}

/// The Review tab's verdict sentence.
pub(super) fn review_verdict_text(verdict: ReviewVerdict) -> String {
    let counted = |count: usize, one: &'static str, many: &'static str| {
        if count == 1 {
            text(one)
        } else {
            crate::localization::format(many, &[("count", &crate::localization::count(count))])
        }
    };
    match verdict {
        ReviewVerdict::NotLoaded => text("lance.media.verdict_not_loaded"),
        ReviewVerdict::Clean { valid } => crate::localization::format(
            "lance.media.verdict_clean",
            &[("valid", &crate::localization::count(valid))],
        ),
        ReviewVerdict::Issues {
            duplicate_groups,
            label_mismatches,
            unreadable,
            valid,
            total,
        } => {
            let mut parts = Vec::new();
            if duplicate_groups > 0 {
                parts.push(counted(
                    duplicate_groups,
                    "lance.media.verdict_duplicates_one",
                    "lance.media.verdict_duplicates",
                ));
            }
            if label_mismatches > 0 {
                parts.push(counted(
                    label_mismatches,
                    "lance.media.verdict_mismatches_one",
                    "lance.media.verdict_mismatches",
                ));
            }
            if unreadable > 0 {
                parts.push(counted(
                    unreadable,
                    "lance.media.verdict_unreadable_one",
                    "lance.media.verdict_unreadable",
                ));
            }
            crate::localization::format(
                "lance.media.verdict_issues",
                &[
                    ("issues", parts.join(", ")),
                    ("valid", crate::localization::count(valid)),
                    ("total", crate::localization::count(total)),
                ],
            )
        }
    }
}

fn review_verdict_tone(verdict: ReviewVerdict) -> VerdictTone {
    match verdict {
        ReviewVerdict::NotLoaded => VerdictTone::Neutral,
        ReviewVerdict::Clean { .. } => VerdictTone::Good,
        ReviewVerdict::Issues { .. } => VerdictTone::Warning,
    }
}
