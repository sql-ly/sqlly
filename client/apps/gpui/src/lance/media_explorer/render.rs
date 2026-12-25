//! Media Explorer header, tabs, status, form and toolbar.

use super::*;
use crate::lance::view_support::DisabledEdge as _;
use crate::lance::view_support::{DisabledWhy as _, reason};

/// Width of one configuration field and the gap between fields, before UI
/// scaling.
const FORM_FIELD_WIDTH: f32 = 190.0;
const FORM_FIELD_GAP: f32 = 12.0;

impl MediaExplorerView {
    pub(super) fn form_disabled(&self) -> bool {
        self.gallery_operation.is_active()
    }

    pub(super) fn any_operation_active(&self) -> bool {
        self.gallery_operation.is_active()
            || self.similar_operation.is_active()
            || self.export_operation.is_active()
            || self.extras.search_operation.is_active()
            || self.extras.temporal_operation.is_active()
    }

    /// The gallery's version, only when it differs from the version the
    /// columns were just read at (the tab's version): the breadcrumb names
    /// the version otherwise.
    pub(super) fn stale_gallery_version(&self) -> Option<u64> {
        gallery_version_note(
            self.gallery
                .as_ref()
                .map(|gallery| gallery.resolved_version),
            self.schema.as_ref().map(|schema| schema.resolved_version),
        )
    }

    pub(super) fn render_header(&self, tabs: AnyElement, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.any_operation_active();
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)))
            .border_b_1()
            .border_color(Theme::border())
            .children(self.stale_gallery_version().map(|version| {
                div()
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .text_color(Theme::text_dim())
                    .child(crate::localization::format(
                        "lance.media.dataset_version",
                        &[("version", &version.to_string())],
                    ))
            }))
            // The page header's "Refresh table" reloads this panel too.
            .child(if busy {
                Button::new("media-cancel")
                    .label(text("lance.media.cancel_button"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.cancel_active_operation(cx);
                    }))
            } else {
                // The first step only until a gallery is loaded; after that
                // the panel's own step (search, preview…) is the primary.
                Button::new("media-load")
                    .when(self.gallery.is_none(), |button| button.primary())
                    .disabled_why(reason(
                        self.schema.is_none(),
                        "lance.disabled_reason.needs_schema",
                    ))
                    .label(text("lance.media.load_gallery_button"))
                    .on_click(cx.listener(|this, _, _, cx| this.load_gallery(cx)))
            })
            // The sub-tabs stand in for the tool's name.
            .map(|controls| crate::lance::view_support::tabbed_header(tabs, controls))
    }

    pub(super) fn render_tabs(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let this = cx.entity();
        sub_tab_bar(
            "media-section-tabs",
            MediaSection::ALL
                .into_iter()
                .map(|section| text(section.tab_key())),
            self.section.index(),
            move |index, _, app| {
                if let Some(section) = MediaSection::at(*index) {
                    this.update(app, |this, cx| {
                        this.show_section(section, cx);
                        cx.notify();
                    });
                }
            },
        )
        // In the bar's free end, so a message appearing or clearing never
        // moves the panel below.
        .suffix(tab_bar_status(
            self.render_status()
                .into_iter()
                .chain(self.render_validation()),
        ))
        .into_any_element()
    }

    pub(super) fn render_status(&self) -> Vec<AnyElement> {
        let mut output = Vec::new();
        for (key, active) in [
            ("lance.media.loading", self.load_operation.is_active()),
            (
                "lance.media.loading_gallery",
                self.gallery_operation.is_active(),
            ),
            (
                "lance.media.finding_neighbors",
                self.similar_operation.is_active(),
            ),
            ("lance.media.exporting", self.export_operation.is_active()),
            (
                "lance.media.searching",
                self.extras.search_operation.is_active(),
            ),
            (
                "lance.media.loading_timing",
                self.extras.temporal_operation.is_active(),
            ),
        ] {
            if active {
                output.push(status_line(key, Theme::info()));
            }
        }
        if self.gallery_operation.phase() == OperationPhase::Cancelled {
            output.push(status_line(
                "lance.media.gallery_cancelled",
                Theme::text_dim(),
            ));
        }
        if self.similar_operation.phase() == OperationPhase::Cancelled {
            output.push(status_line(
                "lance.media.neighbors_cancelled",
                Theme::text_dim(),
            ));
        }
        if let Some(error) = &self.errors.load {
            output.push(status_div(management_error_message(error), Theme::error()));
        }
        if let Some(error) = &self.errors.gallery {
            output.push(status_div(
                format!(
                    "{} {}",
                    text("lance.media.gallery_failed"),
                    management_error_message(error)
                ),
                Theme::error(),
            ));
        }
        if let Some(error) = &self.errors.similar {
            output.push(status_div(
                format!(
                    "{} {}",
                    text("lance.media.neighbors_failed"),
                    management_error_message(error)
                ),
                Theme::error(),
            ));
        }
        if let Some(error) = &self.errors.export {
            output.push(status_div(
                format!(
                    "{} {}",
                    text("lance.media.export_failed"),
                    management_error_message(error)
                ),
                Theme::error(),
            ));
        }
        if let Some(error) = &self.errors.filter_file {
            output.push(status_div(
                format!(
                    "{} {}",
                    text("lance.media.filter_import_failed"),
                    filter_file_error_text(error)
                ),
                Theme::error(),
            ));
        }
        if let Some(paths) = &self.export_path {
            output.push(status_div(
                crate::localization::format("lance.media.exported", &[("paths", paths)]),
                Theme::success(),
            ));
        }
        if let Some(key) = self.status {
            output.push(status_line(key, Theme::text_dim()));
        }
        output
    }

    /// Switches sub-tab. A transient result line ("Gallery loaded.")
    /// belongs to the tab it came from, so it does not follow the switch.
    pub(super) fn show_section(&mut self, section: MediaSection, cx: &mut Context<Self>) {
        self.status = status_after_switch(self.status, self.section, section);
        self.section = section;
        if section == MediaSection::Gallery {
            self.schedule_decodes(cx);
        }
        // Opened from the tab strip: carry over the item selected in the
        // list view or the review queue when nothing is anchored yet or
        // the user picked another item since the anchor was set, so the
        // tab opens on the item they just chose instead of a stale one.
        if section == MediaSection::Neighbors {
            let carried = self.carried_selection(cx);
            if let Some(id) = carried.clone()
                && (self.anchor_id.is_none() || carried != self.carried_id)
                && self.anchor_id.as_ref() != Some(&id)
            {
                self.anchor_id = Some(id);
                self.load_neighbors(cx);
            }
            self.carried_id = carried;
        }
    }

    /// The item selected in the gallery's list view, or else the first
    /// one selected in the review queue.
    pub(super) fn carried_selection(&self, cx: &App) -> Option<String> {
        let listed = (self.gallery_view == GalleryView::List)
            .then_some(self.list_grid.as_ref())
            .flatten()
            .and_then(|grid| selected_source_row(grid, cx))
            .and_then(|row| self.items.get(row))
            .map(|card| card.id.clone());
        listed.or_else(|| self.selected_review_ids(cx).into_iter().next())
    }

    pub(super) fn render_validation(&self) -> Option<AnyElement> {
        self.validation
            .as_ref()
            .map(|error| status_div(validation_text(error.clone()), Theme::warning()))
    }

    /// The configuration as one flowing row of equal-width fields, so a
    /// field never ends up alone under a taller column of others.
    pub(super) fn render_form(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let disabled = self.form_disabled();
        let scoped = self.form.source_kind == MediaSourceKind::ScopedPathColumn;
        let width = px(Theme::scaled(FORM_FIELD_WIDTH));
        let select = |state: &Entity<SelectState<Vec<String>>>| {
            Select::new(state).disabled(disabled).into_any_element()
        };
        let input =
            |state: &Entity<InputState>| Input::new(state).disabled(disabled).into_any_element();
        let sized = |label: &'static str, control: AnyElement| {
            div()
                .w(width)
                .child(field(label, control))
                .into_any_element()
        };
        let mut fields = vec![
            sized("lance.media.id_column_label", select(&self.id_select)),
            sized(
                "lance.media.source_column_label",
                select(&self.source_select),
            ),
            sized("lance.media.source_kind_label", select(&self.kind_select)),
        ];
        if scoped {
            fields.push(
                div()
                    .w(px(Theme::scaled(FORM_FIELD_WIDTH * 2.0 + FORM_FIELD_GAP)))
                    .child(field(
                        "lance.media.approved_root_label",
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(Theme::scaled(6.0)))
                            .child(
                                div().flex_1().min_w_0().child(
                                    Input::new(&self.approved_root_input).disabled(disabled),
                                ),
                            )
                            .child(
                                Button::new("media-browse-root")
                                    .disabled_why(reason(disabled, "lance.disabled_reason.busy"))
                                    .label(text("lance.media.browse_button"))
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.pick_approved_root(cx)),
                                    ),
                            )
                            .into_any_element(),
                    ))
                    .into_any_element(),
            );
        }
        fields.extend([
            sized(
                "lance.media.vector_column_label",
                select(&self.vector_select),
            ),
            sized("lance.media.label_column_label", select(&self.label_select)),
            sized(
                "lance.media.expected_label_column_label",
                select(&self.expected_select),
            ),
            sized("lance.media.metric_label", select(&self.metric_select)),
            sized("lance.media.limit_label", input(&self.limit_input)),
            sized("lance.media.offset_label", input(&self.offset_input)),
            sized("lance.media.top_k_label", input(&self.top_k_input)),
            sized("lance.media.threshold_label", input(&self.threshold_input)),
        ]);
        let mut form = div().flex().flex_col().gap(px(Theme::scaled(8.0))).child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_end()
                .gap(px(Theme::scaled(FORM_FIELD_GAP)))
                .children(fields),
        );
        if scoped {
            form = form.child(self.render_remote_policy(disabled, cx));
        }
        if self.gallery.is_some() {
            form = form.child(
                div().flex().flex_row().child(
                    Button::new("media-form-done")
                        .ghost()
                        .label(text("lance.media.config_hide_button"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.form_open = false;
                            cx.notify();
                        })),
                ),
            );
        }
        form.into_any_element()
    }

    /// The loaded gallery's configuration on one line, with Edit… to open
    /// the full form again.
    pub(super) fn render_form_summary(&self, cx: &mut Context<Self>) -> AnyElement {
        let none = || text("lance.media.config_none");
        let form = &self.form;
        let kind = text(if form.source_kind == MediaSourceKind::ScopedPathColumn {
            "lance.media.source_scoped"
        } else {
            "lance.media.source_inline"
        });
        let metric = text(match form.metric {
            DistanceMetric::L2 => "lance.media.metric_l2",
            DistanceMetric::Dot => "lance.media.metric_dot",
            DistanceMetric::Cosine => "lance.media.metric_cosine",
            DistanceMetric::Hamming => "lance.media.metric_hamming",
        });
        // "vector vector" reads as a stutter: a column whose name already
        // says its role is shown bare, others get the role word.
        let piece = |value: &Option<String>, role: &str, key: &'static str| match value {
            Some(column) if names_its_role(column, role) => column.clone(),
            Some(column) => crate::localization::format(key, &[("column", column.as_str())]),
            None => crate::localization::format(key, &[("column", none().as_str())]),
        };
        let summary = crate::localization::format(
            "lance.media.config_summary",
            &[
                (
                    "id_column",
                    piece(&form.id_column, "id", "lance.media.summary_id"),
                ),
                (
                    "source_column",
                    piece(&form.source_column, "media", "lance.media.summary_media"),
                ),
                ("source_kind", kind),
                (
                    "vector_column",
                    piece(&form.vector_column, "vector", "lance.media.summary_vector"),
                ),
                (
                    "label_column",
                    piece(&form.label_column, "label", "lance.media.summary_label"),
                ),
                ("metric", metric),
                ("limit", form.limit.clone()),
                ("offset", form.offset.clone()),
                ("top_k", form.top_k.clone()),
            ],
        );
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(Theme::scaled(8.0)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .text_color(Theme::text_dim())
                    .child(summary.clone()),
            )
            .child(
                Button::new("media-form-edit")
                    .disabled_edged(self.form_disabled())
                    .label(text("lance.media.config_edit_button"))
                    .tooltip(summary)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.form_open = true;
                        cx.notify();
                    })),
            )
            .into_any_element()
    }

    pub(super) fn render_toolbar(&mut self, cx: &mut Context<Self>) -> AnyElement {
        // A segmented toggle: the active view is a raised segment, not a
        // filled primary button.
        let this = cx.entity().downgrade();
        let views = crate::segmented::segmented_control(
            "media-gallery-view",
            [
                (GalleryView::Cards, text("lance.media.view_cards")),
                (GalleryView::List, text("lance.media.view_list")),
            ],
            self.gallery_view,
            move |view, _, app| {
                let _ = this.update(app, |this, cx| {
                    this.set_gallery_view(view, cx);
                    cx.notify();
                });
            },
        );
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(Theme::scaled(8.0)))
            .child(field(
                "lance.media.filter_label",
                Select::new(&self.filter_select).into_any_element(),
            ))
            .child(field(
                "lance.media.gallery_view_label",
                div()
                    .h_8()
                    .flex()
                    .flex_row()
                    .items_center()
                    .child(views)
                    .into_any_element(),
            ))
            .into_any_element()
    }
}

/// The transient status line to keep after moving from `from` to `to`.
pub(super) fn status_after_switch(
    status: Option<&'static str>,
    from: MediaSection,
    to: MediaSection,
) -> Option<&'static str> {
    if from == to { status } else { None }
}

/// The status line for a finished gallery load. "Gallery loaded." belongs to
/// the Gallery tab: a reload started elsewhere (the head moving after a label
/// write on Review) must not post it on the tab the user is looking at.
pub(super) fn gallery_loaded_status(section: MediaSection) -> Option<&'static str> {
    (section == MediaSection::Gallery).then_some("lance.media.gallery_loaded")
}

/// `gallery`, when it is not the version `schema` was read at.
pub(super) fn gallery_version_note(gallery: Option<u64>, schema: Option<u64>) -> Option<u64> {
    match (gallery, schema) {
        (Some(gallery), Some(schema)) if gallery != schema => Some(gallery),
        _ => None,
    }
}
