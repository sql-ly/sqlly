//! The gallery: a row-virtualized wall of cards whose painted rows drive
//! thumbnail decoding.

use gpui::canvas;

use crate::tooltip::AppTooltip as _;

use super::*;

/// Space between cards, before UI scaling.
const CARD_GAP: f32 = 12.0;

/// Padding inside a card, before UI scaling.
const CARD_PADDING: f32 = 6.0;

/// The card wall fills the height the page leaves below the toolbar, but
/// never gets shorter than this, so a short window still shows whole rows.
const GALLERY_WALL_MIN_HEIGHT: f32 = 420.0;
/// The list view's grid fills the same space, at least this tall.
const GALLERY_LIST_MIN_HEIGHT: f32 = 260.0;
/// Room kept free at the wall's right edge for its scrollbar.
const SCROLLBAR_GUTTER: f32 = 14.0;

impl MediaExplorerView {
    /// The status caption a problem card shows, and its hover text.
    fn card_status_text(&self, card: &GalleryCard) -> (String, String) {
        let status = resolved_card_status(card);
        let mut status_body = text(status_key(&status));
        let mut status_tooltip = None;
        if let Some(unreadable) = unreadable_image(&status) {
            // "Unreadable image (truncated PNG)" on the card; the decoder's
            // own words only on hover.
            status_body = unreadable_summary(&unreadable);
            status_tooltip = Some(crate::localization::format(
                "lance.media.status_unreadable_details",
                &[("summary", &status_body), ("details", &unreadable.detail)],
            ));
        } else {
            // Blocked remote URLs get the localized static-check reason under
            // the current policy; other details are the backend's own text.
            let remote_detail = matches!(&*status, MediaItemStatus::BlockedRemoteUri { .. })
                .then(|| self.remote_block_detail(card.source_reference.as_deref()))
                .flatten();
            if let Some(detail) = remote_detail.as_deref().or(status_detail(&status)) {
                status_body.push_str(": ");
                status_body.push_str(detail);
            }
        }
        let status_tooltip = status_tooltip.unwrap_or_else(|| status_body.clone());
        (status_body, status_tooltip)
    }

    /// One wall row, as tall as the tallest card in the gallery: the wall
    /// is a uniform list, so every row shares one height. A problem
    /// status is measured at the current card width, so a status that
    /// fits on one line never leaves an empty second line under it.
    fn wall_row_height(&mut self, cx: &App) -> f32 {
        let key = (
            self.items_revision,
            self.card_width.to_bits(),
            Theme::font_size().to_bits(),
            crate::localization::chrome_revision(),
        );
        if let Some((cached_key, height)) = self.row_height_cache
            && cached_key == key
        {
            return height;
        }
        let inner_width = self.card_width - 2.0 * Theme::scaled(CARD_PADDING) - 2.0;
        let mut wrapper = None;
        let height = self
            .items
            .iter()
            .map(|card| {
                let mut status_lines = 0;
                if card_has_status(card) {
                    let (status, _) = self.card_status_text(card);
                    let wrapper = wrapper.get_or_insert_with(|| {
                        cx.text_system()
                            .line_wrapper(Theme::ui_font(), px(Theme::font_size_ratio(0.8)))
                    });
                    let fragments = [gpui::LineFragment::text(&status)];
                    // A point of slack, so text that only just fits by the
                    // measurement still gets its second line if the drawn
                    // run is a hair wider.
                    let breaks = wrapper
                        .wrap_line(
                            &fragments,
                            px((inner_width - 1.0).max(1.0)),
                            gpui::IndentAdjustment::NoIndent,
                        )
                        .count();
                    status_lines = breaks + 1;
                }
                card_row_height(card, status_lines)
            })
            .fold(0.0, f32::max);
        self.row_height_cache = Some((key, height));
        height
    }

    pub(super) fn render_card(
        &self,
        index: usize,
        card: &GalleryCard,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let selected = self.anchor_id.as_deref() == Some(card.id.as_str());
        // The frame the thumbnail fills: the card's inner width (padding
        // and border off) by the thumbnail edge.
        let frame = (
            self.card_width - 2.0 * Theme::scaled(CARD_PADDING) - 2.0,
            Theme::scaled(THUMBNAIL_EDGE as f32),
        );
        let media: AnyElement = match self.thumbnails.get(&card.id) {
            Some(image) => {
                let (width, height) = self
                    .thumbnail_sizes
                    .get(&card.id)
                    .copied()
                    .unwrap_or((THUMBNAIL_EDGE, THUMBNAIL_EDGE));
                let (width, height) = fit_inside(width, height, frame.0, frame.1);
                img(image.clone())
                    .w(px(width))
                    .h(px(height))
                    .into_any_element()
            }
            None => media_placeholder(card, self.decoded.contains(&card.id)),
        };
        let mut label_line = match &card.label {
            Some(label) => card_line(label.clone(), Theme::text()),
            None => card_line(text("lance.media.unlabeled"), Theme::text_dim()),
        };
        if card.label_mismatch {
            label_line = card_line(
                crate::localization::format(
                    "lance.media.expected_label",
                    &[("label", card.expected_label.as_deref().unwrap_or(""))],
                ),
                Theme::warning(),
            );
        }
        let (status_body, status_tooltip) = self.card_status_text(card);
        div()
            .id(("media-card", index))
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(4.0)))
            .p(px(Theme::scaled(CARD_PADDING)))
            .w(px(self.card_width))
            // Every card is the same height whatever captions it carries;
            // the row height fits the tallest card in the loaded gallery.
            .h(px(self.card_row_height - Theme::scaled(CARD_GAP)))
            .overflow_hidden()
            .border_1()
            .border_color(Theme::border())
            .rounded(px(Theme::scaled(6.0)))
            // Selected: the accent-tint fill lists use, not an accent border.
            .bg(if selected {
                Theme::selection_fill()
            } else {
                Theme::panel_bg()
            })
            .cursor_pointer()
            .hover(move |style| {
                style.bg(if selected {
                    Theme::selection_hover_fill()
                } else {
                    Theme::row_hover()
                })
            })
            .on_click(cx.listener(move |this, _, _, cx| this.select_card(index, cx)))
            .child(
                div()
                    .w_full()
                    .h(px(frame.1))
                    .flex()
                    .items_center()
                    .justify_center()
                    .overflow_hidden()
                    .rounded(px(Theme::scaled(4.0)))
                    .bg(Theme::bg())
                    .child(media),
            )
            // The anchor tag sits on the id line rather than taking a line of
            // its own, so selecting a card never changes the row height.
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(Theme::scaled(4.0)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(card_line(card.id.clone(), Theme::text())),
                    )
                    .children(selected.then(|| {
                        div()
                            .flex_shrink_0()
                            .child(card_line(text("lance.media.anchor_badge"), Theme::text()))
                    })),
            )
            .child(label_line)
            // The status can carry a reason ("Corrupt or unsupported: …"):
            // two lines here, the whole text on hover. A readable item shows
            // no status at all, so the problem cards stand out.
            .children(card_has_status(card).then(|| {
                let status = resolved_card_status(card);
                div()
                    .id(("media-card-status", index))
                    .text_size(px(Theme::font_size_ratio(0.8)))
                    .line_height(px(card_line_height()))
                    .text_color(status_color(&status))
                    .line_clamp(2)
                    .text_ellipsis()
                    .child(status_body.clone())
                    .app_tooltip_wrapping(status_tooltip)
            }))
            .children(card.duplicate_group.map(|(group, size)| {
                card_line(
                    crate::localization::format(
                        "lance.media.duplicate_group",
                        &[
                            ("group", &group.to_string()),
                            ("size", &crate::localization::count(size)),
                        ],
                    ),
                    // A hint to review, not a verified error.
                    Theme::warning(),
                )
            }))
            .into_any_element()
    }

    /// The card wall is virtualized by rows: only the painted rows build
    /// card elements, and the painted range drives thumbnail decoding.
    pub(super) fn render_card_wall(
        &mut self,
        available_width: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let gap = Theme::scaled(CARD_GAP);
        let card_width = Theme::scaled(THUMBNAIL_EDGE as f32 + 16.0);
        // The window width includes the explorer and any side panes, so it
        // only serves the first frame; after that the wall's own painted
        // width decides how many whole cards fit, and the last card wraps
        // instead of being clipped.
        let measured = self.wall_width;
        // The cards stop short of the wall's right edge by the scrollbar's
        // gutter, so the always-shown thumb never sits on the last card.
        let width = measured.unwrap_or(available_width - Theme::scaled(24.0))
            - Theme::scaled(SCROLLBAR_GUTTER);
        let per_row = cards_per_row(width, card_width, gap);
        self.card_width = card_fill_width(width, card_width, gap, per_row);
        if per_row != self.cards_per_row {
            self.cards_per_row = per_row;
            self.visible_rows = 0..0;
        }
        let rows = row_count(self.items.len(), per_row);
        let row_height = self.wall_row_height(cx);
        self.card_row_height = row_height;
        let wall = uniform_list(
            "media-card-wall",
            rows,
            cx.processor(
                move |this: &mut Self, range: std::ops::Range<usize>, _window, cx| {
                    // The list also asks for its first row alone to measure
                    // the row size, twice a frame; that is not what is on
                    // screen, so it must not move the decode window. The
                    // wall is always taller than one row, so a real painted
                    // range is never just the first row of several.
                    let measuring = range == (0..1) && rows > 1;
                    if !measuring && this.visible_rows != range {
                        this.visible_rows = range.clone();
                        let entity = cx.entity();
                        cx.defer(move |cx| {
                            entity.update(cx, |this, cx| this.schedule_decodes(cx));
                        });
                    }
                    range
                        .map(|row| {
                            let start = row * per_row;
                            let end = (start + per_row).min(this.items.len());
                            let cards: Vec<AnyElement> = (start..end)
                                .map(|index| {
                                    let card = this.items[index].clone();
                                    this.render_card(index, &card, cx)
                                })
                                .collect();
                            div()
                                .h(px(row_height))
                                .flex()
                                .flex_row()
                                .items_start()
                                .gap(px(gap))
                                .children(cards)
                                .into_any_element()
                        })
                        .collect::<Vec<_>>()
                },
            ),
        )
        .track_scroll(&self.gallery_scroll)
        .size_full();
        // The page around the wall is a Scrollable, which claims the wheel in
        // the capture phase; only a nested ScrollBounce gets it back, so a
        // bare list here never scrolled past its first rows.
        let wall = div()
            .relative()
            .flex_1()
            .min_h(px(Theme::scaled(GALLERY_WALL_MIN_HEIGHT)))
            .w_full()
            .child(gpui_base::ScrollBounce::new(
                "media-card-wall-bounce",
                &self.gallery_scroll,
                wall,
            ))
            // The wall scrolls on its own inside the page, so it shows its
            // own scrollbar: where the reader is and that there is more.
            // Always shown, not only while the wheel moves it: a wall that
            // scrolls inside a scrolling page needs a visible handle to drag.
            .child(
                gpui_component::scroll::Scrollbar::vertical(&self.gallery_scroll)
                    .mode(gpui_component::scroll::ScrollbarMode::Always),
            );
        let entity = cx.entity();
        let probe = canvas(
            move |bounds, _window, cx| {
                let width = f32::from(bounds.size.width);
                if measured.is_none_or(|known| (known - width).abs() > 0.5) {
                    cx.defer(move |cx| {
                        entity.update(cx, |this, cx| {
                            this.wall_width = Some(width);
                            cx.notify();
                        });
                    });
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full();
        div()
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(Theme::scaled(GALLERY_WALL_MIN_HEIGHT)))
            .w_full()
            .child(probe)
            .child(wall)
            .into_any_element()
    }

    pub(super) fn render_gallery(
        &mut self,
        available_width: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut body = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)));
        if self.historical() {
            body = body.child(note_text("lance.media.historical_note"));
        }
        body = body.child(note_text("lance.media.disclaimer"));
        body = body.child(if self.gallery.is_some() && !self.form_open {
            self.render_form_summary(cx)
        } else {
            self.render_form(cx)
        });
        body = body.child(self.render_toolbar(cx));
        let Some(gallery) = self.gallery.as_deref() else {
            return body
                .child(empty_text("lance.media.no_gallery"))
                .into_any_element();
        };
        let preview_budget_exhausted = gallery.preview_budget_exhausted;
        let preview_bytes_retained = gallery.preview_bytes_retained;
        let total_items = gallery.items.len();
        if preview_budget_exhausted {
            body = body.child(warning_text(crate::localization::format(
                "lance.media.preview_budget_exhausted",
                &[("mib", &mib(preview_bytes_retained))],
            )));
        }
        body = body.child(muted(crate::localization::format(
            "lance.media.gallery_summary",
            &[
                ("visible", &crate::localization::count(self.items.len())),
                ("total", &crate::localization::count(total_items)),
            ],
        )));
        match self.gallery_view {
            GalleryView::List => {
                // The grid takes the height left under the toolbar instead
                // of stopping at a fixed height above an empty page.
                let grid = self.list_grid.clone();
                let pane = resizable_pane(
                    "lance.media.gallery_list_label",
                    grid.as_ref(),
                    "lance.media.no_items",
                    0.0,
                    cx,
                );
                body.child(if grid.is_some() {
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_h(px(Theme::scaled(GALLERY_LIST_MIN_HEIGHT)))
                        .child(pane)
                        .into_any_element()
                } else {
                    pane
                })
                .into_any_element()
            }
            GalleryView::Cards => {
                if self.items.is_empty() {
                    body = body.child(empty_text("lance.media.no_items"));
                } else {
                    body = body.child(self.render_card_wall(available_width, cx));
                }
                body.into_any_element()
            }
        }
    }
}

/// Height of one caption line on a card; set on the line itself so the
/// row height below matches what is drawn.
fn card_line_height() -> f32 {
    (Theme::font_size_ratio(0.8) * 1.5).ceil()
}

/// One card: the thumbnail, padding, border, and its caption blocks (see
/// `card_caption_layout`) with the gap above each, plus the row gap.
fn card_row_height(card: &GalleryCard, status_lines: usize) -> f32 {
    let (blocks, lines) = card_caption_layout(card, status_lines);
    (Theme::scaled(THUMBNAIL_EDGE as f32)
        + 2.0 * Theme::scaled(CARD_PADDING)
        + 2.0
        + blocks as f32 * Theme::scaled(4.0)
        + lines as f32 * card_line_height()
        + Theme::scaled(CARD_GAP))
    .ceil()
}

/// What a card or the anchor summary shows where no thumbnail could be
/// drawn. A problem item already names its problem in the status line
/// under the frame ("Unreadable image (truncated PNG)"), so the frame only
/// carries a quiet mark rather than saying it a second time; a readable
/// item without a preview (budget full, format not decoded, still
/// loading) says why in plain dim text.
pub(super) fn media_placeholder(card: &GalleryCard, decoded: bool) -> AnyElement {
    if card_has_status(card) {
        return gpui_component::Icon::new(gpui_component::IconName::TriangleAlert)
            .size(px(Theme::scaled(24.0)))
            .text_color(Theme::text_dim())
            .into_any_element();
    }
    // Wraps (up to three lines, centered) so a long reason never runs past
    // the card edge on a narrow card.
    div()
        .w_full()
        .px(px(Theme::scaled(8.0)))
        .text_center()
        .text_size(px(Theme::font_size_ratio(0.8)))
        .text_color(Theme::text_dim())
        .line_clamp(3)
        .text_ellipsis()
        .child(text(placeholder_key(card, decoded)))
        .into_any_element()
}

pub(super) fn card_line(body: String, color: Hsla) -> AnyElement {
    div()
        .text_size(px(Theme::font_size_ratio(0.8)))
        .line_height(px(card_line_height()))
        .text_color(color)
        .truncate()
        .child(body)
        .into_any_element()
}
