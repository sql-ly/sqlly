//! The PCA scatter plot: point selection, lasso, legend and painting.

use crate::lance::view_support::{DisabledWhy as _, reason};
use gpui::TextAlign;
use gpui_component::checkbox::Checkbox;

use crate::lance::view_support::shape_label;

use super::*;

const CLICK_HIT_RADIUS_PX: f32 = 14.0;

fn version_overlay_color(role: VersionOverlayColorRole) -> Hsla {
    match role {
        VersionOverlayColorRole::Moved => Theme::warning(),
        VersionOverlayColorRole::Added => Theme::success(),
        VersionOverlayColorRole::Removed => Theme::error(),
        VersionOverlayColorRole::Unchanged => Theme::text_dim(),
    }
}

fn category_color(category: ScatterPointCategory) -> Hsla {
    match category {
        ScatterPointCategory::MissedByAnn => Theme::error(),
        ScatterPointCategory::Outlier => Theme::warning(),
        ScatterPointCategory::Duplicate => Theme::info(),
        ScatterPointCategory::VersionDrift => Theme::accent(),
        ScatterPointCategory::Normal => Theme::text_dim(),
    }
}

fn scatter_theme_key() -> ScatterThemeKey {
    let palette = std::array::from_fn(Theme::categorical);
    (Theme::text_dim(), palette)
}

impl ObservatoryView {
    /// The points to paint, thinned to [`MAX_SCATTER_POINTS`] with selected
    /// points always kept. Memoized until points, selection, scale, or theme
    /// colors change so lasso drags do not rebuild on every mouse move.
    pub(super) fn scatter_points(&mut self) -> Arc<Vec<ScatterPoint>> {
        let theme_key = scatter_theme_key();
        if let Some(cache) = &self.scatter_points_cache
            && cache.theme_key == theme_key
        {
            return Arc::clone(&cache.points);
        }
        let (dim, palette) = theme_key;
        let has_selection = !self.selected_ids.is_empty();
        let selected: std::collections::HashSet<&str> =
            self.selected_ids.iter().map(String::as_str).collect();
        let both_ids: std::collections::HashSet<&str> = self
            .query_overlay
            .as_ref()
            .map(|o| o.both_ids.iter().map(String::as_str).collect())
            .unwrap_or_default();
        let exact_only_ids: std::collections::HashSet<&str> = self
            .query_overlay
            .as_ref()
            .map(|o| o.exact_only_ids.iter().map(String::as_str).collect())
            .unwrap_or_default();
        let ann_only_ids: std::collections::HashSet<&str> = self
            .query_overlay
            .as_ref()
            .map(|o| o.ann_only_ids.iter().map(String::as_str).collect())
            .unwrap_or_default();
        let points = Arc::new(
            scatter_paint_indices(self.points.len(), MAX_SCATTER_POINTS, |index| {
                let id = self.points[index].id.as_str();
                selected.contains(id)
                    || both_ids.contains(id)
                    || exact_only_ids.contains(id)
                    || ann_only_ids.contains(id)
            })
            .into_iter()
            .map(|index| &self.points[index])
            .filter_map(|point| {
                let plane = self.scatter_scale.place(point.x, point.y)?;
                let color = point
                    .label
                    .as_ref()
                    .and_then(|label| self.color_indices.get(label))
                    .map(|index| palette[*index % palette.len()])
                    .unwrap_or(dim);
                let id = point.id.as_str();
                let overlay = if exact_only_ids.contains(id) {
                    OverlayRole::ExactOnly
                } else if both_ids.contains(id) {
                    OverlayRole::Both
                } else if ann_only_ids.contains(id) {
                    OverlayRole::AnnOnly
                } else {
                    OverlayRole::None
                };
                Some(ScatterPoint {
                    plane,
                    color,
                    selected: !has_selection || selected.contains(id),
                    overlay,
                })
            })
            .collect(),
        );
        self.scatter_points_cache = Some(CachedScatterPoints {
            theme_key,
            points: Arc::clone(&points),
        });
        points
    }

    pub(super) fn legend(&self) -> (Vec<LegendEntry>, usize) {
        let Some(report) = &self.report else {
            return (Vec::new(), 0);
        };
        let mut entries: Vec<LegendEntry> = report
            .label_counts
            .iter()
            .filter(|(label, _)| label.as_str() != NULL_LABEL)
            .map(|(label, count)| LegendEntry {
                label: label.clone(),
                count: *count,
                color: self
                    .color_indices
                    .get(label)
                    .map(|index| Theme::categorical(*index))
                    .unwrap_or_else(Theme::text_dim),
            })
            .collect();
        let unlabeled = report.label_counts.get(NULL_LABEL).copied().unwrap_or(0);
        if unlabeled > 0 {
            entries.push(LegendEntry {
                label: crate::localization::text("lance.observatory.unlabeled").to_string(),
                count: unlabeled,
                color: Theme::text_dim(),
            });
        }
        let total = entries.len();
        entries.truncate(LEGEND_LIMIT);
        (entries, total.saturating_sub(LEGEND_LIMIT))
    }

    fn active_version_overlay(&self) -> Option<&VersionOverlayReport> {
        self.run
            .as_ref()?
            .version_overlay
            .as_ref()
            .filter(|_| self.show_version_overlay)
    }

    fn has_media_columns(&self) -> bool {
        self.schema.as_ref().is_some_and(|schema| {
            !schema.binary_columns.is_empty()
                || schema.text_columns.iter().any(|column| {
                    let lower = column.to_ascii_lowercase();
                    lower.contains("image")
                        || lower.contains("media")
                        || lower.contains("audio")
                        || lower.contains("video")
                        || lower.contains("path")
                        || lower.contains("uri")
                        || lower.contains("url")
                })
        })
    }

    fn hit_test_at(
        &self,
        layout: ScatterLayout,
        position: Point<Pixels>,
    ) -> Option<SelectedScatterPoint> {
        let exact_only_ids: std::collections::HashSet<&str> = self
            .query_overlay
            .as_ref()
            .map(|o| o.exact_only_ids.iter().map(String::as_str).collect())
            .unwrap_or_default();
        let mut outlier_ids: std::collections::HashSet<&str> = self
            .report
            .as_ref()
            .map(|r| {
                r.suspicious_norm_outliers
                    .example_ids
                    .iter()
                    .map(String::as_str)
                    .collect()
            })
            .unwrap_or_default();
        if let Some(ids) = self
            .run
            .as_ref()
            .and_then(|run| run.anomaly_ids.ids.get(&AnomalyClass::NormOutlier))
        {
            outlier_ids.extend(ids.iter().map(String::as_str));
        }
        let dup_partners = self
            .report
            .as_ref()
            .map(|r| duplicate_partner_map(r))
            .unwrap_or_default();
        let mut dup_ids: std::collections::HashSet<&str> =
            dup_partners.keys().map(String::as_str).collect();
        if let Some(ids) = self
            .run
            .as_ref()
            .and_then(|run| run.anomaly_ids.ids.get(&AnomalyClass::DuplicateVector))
        {
            dup_ids.extend(ids.iter().map(String::as_str));
        }

        let candidates: Vec<HitCandidate> = if let Some(overlay) = self.active_version_overlay() {
            let point_by_id: std::collections::HashMap<&str, &PcaPoint2d> = self
                .points
                .iter()
                .map(|point| (point.id.as_str(), point))
                .collect();
            project_version_overlay(overlay, &self.scatter_scale)
                .into_iter()
                .map(|entry| {
                    let plane = match entry.status {
                        VersionPointStatus::Moved | VersionPointStatus::OnlyInCompare => {
                            entry.to_plane.unwrap_or(entry.from_plane)
                        }
                        VersionPointStatus::Unchanged | VersionPointStatus::OnlyInBase => {
                            entry.from_plane
                        }
                    };
                    let (screen_x, screen_y) = layout.window(plane);
                    let id = entry.key.as_str();
                    let category = if exact_only_ids.contains(id) {
                        ScatterPointCategory::MissedByAnn
                    } else if outlier_ids.contains(id) {
                        ScatterPointCategory::Outlier
                    } else if dup_ids.contains(id) {
                        ScatterPointCategory::Duplicate
                    } else if entry.status != VersionPointStatus::Unchanged {
                        ScatterPointCategory::VersionDrift
                    } else {
                        ScatterPointCategory::Normal
                    };
                    let (x, y) = match (entry.x_b, entry.y_b) {
                        (Some(xb), Some(yb))
                            if matches!(
                                entry.status,
                                VersionPointStatus::Moved | VersionPointStatus::OnlyInCompare
                            ) =>
                        {
                            (f64::from(xb), f64::from(yb))
                        }
                        _ => (f64::from(entry.x_a), f64::from(entry.y_a)),
                    };
                    let base = point_by_id.get(id).copied();
                    HitCandidate {
                        row_id: entry.key.clone(),
                        category,
                        screen_x,
                        screen_y,
                        plane,
                        x,
                        y,
                        norm: base.map(|p| p.norm),
                        label: base.and_then(|p| p.label.clone()),
                        displacement: entry.displacement,
                        cosine_drift: entry.cosine_drift,
                        duplicate_partner_id: dup_partners.get(id).cloned(),
                    }
                })
                .collect()
        } else {
            let selected: std::collections::HashSet<&str> =
                self.selected_ids.iter().map(String::as_str).collect();
            let both_ids: std::collections::HashSet<&str> = self
                .query_overlay
                .as_ref()
                .map(|o| o.both_ids.iter().map(String::as_str).collect())
                .unwrap_or_default();
            let ann_only_ids: std::collections::HashSet<&str> = self
                .query_overlay
                .as_ref()
                .map(|o| o.ann_only_ids.iter().map(String::as_str).collect())
                .unwrap_or_default();
            scatter_paint_indices(self.points.len(), MAX_SCATTER_POINTS, |index| {
                let id = self.points[index].id.as_str();
                selected.contains(id)
                    || both_ids.contains(id)
                    || exact_only_ids.contains(id)
                    || ann_only_ids.contains(id)
                    || outlier_ids.contains(id)
                    || dup_ids.contains(id)
            })
            .into_iter()
            .filter_map(|index| {
                let point = &self.points[index];
                let plane = self.scatter_scale.place(point.x, point.y)?;
                let (screen_x, screen_y) = layout.window(plane);
                let id = point.id.as_str();
                let category = if exact_only_ids.contains(id) {
                    ScatterPointCategory::MissedByAnn
                } else if outlier_ids.contains(id) {
                    ScatterPointCategory::Outlier
                } else if dup_ids.contains(id) {
                    ScatterPointCategory::Duplicate
                } else {
                    ScatterPointCategory::Normal
                };
                Some(HitCandidate {
                    row_id: point.id.clone(),
                    category,
                    screen_x,
                    screen_y,
                    plane,
                    x: point.x,
                    y: point.y,
                    norm: Some(point.norm),
                    label: point.label.clone(),
                    displacement: None,
                    cosine_drift: None,
                    duplicate_partner_id: dup_partners.get(id).cloned(),
                })
            })
            .collect()
        };

        hit_test_scatter(
            &candidates,
            f32::from(position.x),
            f32::from(position.y),
            Theme::scaled(CLICK_HIT_RADIUS_PX),
            self.query_overlay_vector.clone(),
        )
    }

    pub(super) fn on_scatter_down(&mut self, event: &MouseDownEvent, cx: &mut Context<Self>) {
        let Some(layout) = self.scatter_layout.get() else {
            return;
        };
        if event.click_count >= 2 {
            self.clear_selection(cx);
            return;
        }
        self.selected_point = self.hit_test_at(layout, event.position);
        self.lasso.begin(layout.plane(event.position));
        self.refresh_lasso_selection();
        self.rebuild_points_grid(cx);
        cx.notify();
    }

    pub(super) fn on_scatter_move(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        if !self.lasso.active {
            return;
        }
        if !event.dragging() {
            // The button was released outside the canvas; finish here.
            self.lasso.finish();
            self.rebuild_points_grid(cx);
            cx.notify();
            return;
        }
        let Some(layout) = self.scatter_layout.get() else {
            return;
        };
        self.lasso.extend(layout.plane(event.position));
        if self.lasso.is_enclosing() {
            self.selected_point = None;
        }
        self.refresh_lasso_selection();
        cx.notify();
    }

    pub(super) fn on_scatter_up(&mut self, cx: &mut Context<Self>) {
        if self.lasso.active {
            self.lasso.finish();
            if !self.lasso.is_enclosing() {
                self.refresh_lasso_selection();
            }
            // The table follows the selection once the loop is drawn, not on
            // every drag step.
            self.rebuild_points_grid(cx);
            cx.notify();
        }
    }

    pub(super) fn refresh_lasso_selection(&mut self) {
        let selected = self.lasso.selection(&self.points, &self.scatter_scale);
        if self.selected_ids != selected {
            self.selected_ids = selected;
            self.scatter_points_cache = None;
        }
    }

    pub(super) fn render_scatter(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let mut body = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)));
        body = body.child(self.render_projection_choice(cx));
        let Some(report) = self.report.clone() else {
            return body
                .child(empty_text("lance.observatory.no_report"))
                .into_any_element();
        };
        if let Some(element) = self.render_projection_outcome() {
            body = body.child(element);
        }
        let Some(pca) = report.pca.as_ref() else {
            return body
                .child(empty_text("lance.observatory.no_pca"))
                .into_any_element();
        };
        let (legend, more) = self.legend();
        let has_selection = !self.selected_ids.is_empty();
        body = body.child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(Theme::scaled(8.0)))
                .items_center()
                .child(section_label("lance.observatory.scatter_label"))
                .child(
                    div()
                        .text_size(px(Theme::font_size_ratio(0.85)))
                        .text_color(Theme::text_dim())
                        .child(format!(
                            "{} · {}",
                            crate::localization::format(
                                "lance.observatory.pca_variance",
                                &[
                                    (
                                        "first",
                                        &crate::localization::decimal(
                                            pca.explained_variance_ratio[0] * 100.0,
                                            1
                                        )
                                    ),
                                    (
                                        "second",
                                        &crate::localization::decimal(
                                            pca.explained_variance_ratio[1] * 100.0,
                                            1
                                        )
                                    ),
                                ],
                            ),
                            crate::localization::format(
                                "lance.observatory.sampled_points",
                                &[("count", &crate::localization::count(pca.sample_size))]
                            ),
                        )),
                ),
        );
        // The service's caveat is one fixed English sentence; word it from
        // the catalog so it follows the app language.
        if !pca.caveat.is_empty() {
            body = body.child(note_text("lance.observatory.pca_caveat"));
        }
        if let Some(key) = spread_note_key(ScatterSpread::of(&self.points)) {
            body = body.child(note_text(key));
        }
        if self.points.len() > MAX_SCATTER_POINTS {
            body = body.child(note(crate::localization::format(
                "lance.observatory.scatter_thinned",
                &[
                    ("shown", &MAX_SCATTER_POINTS.to_string()),
                    ("total", &crate::localization::count(self.points.len())),
                ],
            )));
        }
        body = body.child(self.render_query_overlay_bar(cx));
        if let Some(overlay_bar) = self.render_version_overlay_bar(cx) {
            body = body.child(overlay_bar);
        }
        let version_legend = self
            .active_version_overlay()
            .map(|overlay| self.render_version_overlay_legend(overlay));
        body = body.child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(Theme::scaled(12.0)))
                .items_start()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(Theme::scaled(4.0)))
                        .w(px(Theme::scaled(260.0)))
                        .map(|col| match version_legend {
                            Some(items) => col.children(items),
                            None => col
                                .child(section_label("lance.observatory.legend_label"))
                                .children(legend.iter().map(legend_row))
                                .when(legend.is_empty(), |element| {
                                    element.child(note_text("lance.observatory.legend_no_labels"))
                                })
                                .when(more > 0, |element| {
                                    element.child(
                                        div()
                                            .text_size(px(Theme::font_size_ratio(0.82)))
                                            .text_color(Theme::text_dim())
                                            .child(crate::localization::format(
                                                "lance.observatory.legend_more",
                                                &[("count", &crate::localization::count(more))],
                                            )),
                                    )
                                }),
                        }),
                )
                .child(
                    div()
                        .id("observatory-scatter")
                        .flex_1()
                        .min_w(px(Theme::scaled(280.0)))
                        .h(px(Theme::scaled(320.0)))
                        .relative()
                        .overflow_hidden()
                        .cursor(CursorStyle::Crosshair)
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, event: &MouseDownEvent, _, cx| {
                                this.on_scatter_down(event, cx)
                            }),
                        )
                        .child(self.scatter_element(cx)),
                ),
        );
        if let Some(action_bar) = self.render_selected_point_bar(cx) {
            body = body.child(action_bar);
        }
        body = body.child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(Theme::scaled(8.0)))
                .items_center()
                .child(
                    div()
                        .text_size(px(Theme::font_size_ratio(0.85)))
                        .text_color(Theme::text_dim())
                        .child(if has_selection {
                            crate::localization::format(
                                "lance.observatory.selection_summary",
                                &[(
                                    "count",
                                    &crate::localization::count(self.selected_ids.len()),
                                )],
                            )
                        } else {
                            crate::localization::text("lance.observatory.scatter_hint").to_string()
                        }),
                )
                .child(
                    Button::new("observatory-clear-selection")
                        .disabled_why(reason(
                            !has_selection,
                            "lance.disabled_reason.observatory_needs_selection",
                        ))
                        .label(crate::localization::text(
                            "lance.observatory.clear_selection_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.clear_selection(cx))),
                )
                .child(
                    Button::new("observatory-show-point")
                        .disabled_why(
                            reason(
                                self.points_grid.is_none(),
                                "lance.disabled_reason.observatory_needs_points",
                            )
                            .or_else(|| {
                                reason(
                                    self.records_operation.is_active(),
                                    "lance.disabled_reason.busy",
                                )
                            }),
                        )
                        .label(crate::localization::text(
                            "lance.observatory.show_point_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.look_up_point(cx))),
                )
                .child(
                    Button::new("observatory-show-selection")
                        .disabled_why(
                            reason(
                                !has_selection,
                                "lance.disabled_reason.observatory_needs_selection",
                            )
                            .or_else(|| {
                                reason(
                                    self.records_operation.is_active(),
                                    "lance.disabled_reason.busy",
                                )
                            }),
                        )
                        .label(crate::localization::text(
                            "lance.observatory.show_selection_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.look_up_selection(cx))),
                ),
        );
        body.child(crate::lance::view_support::sized_grid_pane(
            "lance.observatory.points_label",
            self.points_grid.as_ref(),
            "lance.observatory.no_points",
            190.0,
            cx,
        ))
        .child(crate::lance::view_support::sized_grid_pane(
            "lance.observatory.selection_records_label",
            self.record_grid.as_ref(),
            "lance.observatory.no_selection_records",
            190.0,
            cx,
        ))
        .into_any_element()
    }

    /// The scatter plot plus the drag listeners that are only armed while a
    /// lasso is being drawn.
    pub(super) fn scatter_element(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity();
        let layout_cell = self.scatter_layout.clone();
        let points = self.scatter_points();
        let lasso = self.lasso.clone();
        let dragging = lasso.active;
        let query_plane = self
            .query_overlay
            .as_ref()
            .and_then(|o| self.scatter_scale.place(o.query_xy.0, o.query_xy.1));
        let version_overlay = self
            .active_version_overlay()
            .map(|overlay| project_version_overlay(overlay, &self.scatter_scale));
        let selected_point = self.selected_point.clone();
        canvas(
            |_, _, _| (),
            move |bounds, (), window, cx| {
                layout_cell.set(Some(scatter_layout(bounds)));
                paint_scatter(
                    bounds,
                    &points,
                    version_overlay.as_deref(),
                    query_plane,
                    selected_point.as_ref(),
                    &lasso,
                    window,
                    cx,
                );
                if dragging {
                    let moved = entity.clone();
                    window.on_mouse_event(move |event: &MouseMoveEvent, phase, _window, cx| {
                        if phase == DispatchPhase::Bubble {
                            moved.update(cx, |this, cx| this.on_scatter_move(event, cx));
                        }
                    });
                    let released = entity;
                    window.on_mouse_event(move |event: &MouseUpEvent, phase, _window, cx| {
                        if phase == DispatchPhase::Bubble && event.button == MouseButton::Left {
                            released.update(cx, |this, cx| this.on_scatter_up(cx));
                        }
                    });
                }
            },
        )
        .size_full()
    }

    fn render_version_overlay_bar(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let overlay = self.run.as_ref()?.version_overlay.as_ref()?;
        let stats = VersionOverlayStats::from_report(overlay);
        Some(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(Theme::scaled(10.0)))
                .child(
                    Checkbox::new("observatory-toggle-version-overlay")
                        .label(crate::localization::format(
                            "lance.observatory.version_overlay_toggle",
                            &[
                                ("base", &stats.base_version.to_string()),
                                ("compare", &stats.compare_version.to_string()),
                            ],
                        ))
                        .checked(self.show_version_overlay)
                        .on_click(cx.listener(|this, checked: &bool, _, cx| {
                            this.show_version_overlay = *checked;
                            this.selected_point = None;
                            cx.notify();
                        })),
                )
                .child(note(crate::localization::format(
                    "lance.observatory.version_overlay_summary",
                    &[
                        ("moved", &crate::localization::count(stats.moved_count)),
                        (
                            "mean",
                            &crate::localization::decimal(f64::from(stats.mean_displacement), 3),
                        ),
                        (
                            "max",
                            &crate::localization::decimal(f64::from(stats.max_displacement), 3),
                        ),
                    ],
                )))
                .into_any_element(),
        )
    }

    fn render_version_overlay_legend(&self, overlay: &VersionOverlayReport) -> Vec<AnyElement> {
        let stats = VersionOverlayStats::from_report(overlay);
        let entries = [
            LegendEntry {
                label: crate::localization::text("lance.observatory.version_status_moved")
                    .to_string(),
                count: stats.moved_count,
                color: version_overlay_color(VersionOverlayColorRole::Moved),
            },
            LegendEntry {
                label: crate::localization::format(
                    "lance.observatory.version_status_added",
                    &[("version", &stats.compare_version.to_string())],
                ),
                count: stats.added_count,
                color: version_overlay_color(VersionOverlayColorRole::Added),
            },
            LegendEntry {
                label: crate::localization::format(
                    "lance.observatory.version_status_removed",
                    &[("version", &stats.base_version.to_string())],
                ),
                count: stats.removed_count,
                color: version_overlay_color(VersionOverlayColorRole::Removed),
            },
            LegendEntry {
                label: crate::localization::text("lance.observatory.version_status_unchanged")
                    .to_string(),
                count: stats.unchanged_count,
                color: version_overlay_color(VersionOverlayColorRole::Unchanged),
            },
        ];
        let mut items = Vec::with_capacity(entries.len() + 2);
        items.push(section_label(
            "lance.observatory.version_overlay_legend_label",
        ));
        items.extend(entries.iter().map(legend_row));
        items.push(note(crate::localization::format(
            "lance.observatory.version_overlay_summary",
            &[
                ("moved", &crate::localization::count(stats.moved_count)),
                (
                    "mean",
                    &crate::localization::decimal(f64::from(stats.mean_displacement), 3),
                ),
                (
                    "max",
                    &crate::localization::decimal(f64::from(stats.max_displacement), 3),
                ),
            ],
        )));
        items
    }

    fn render_selected_point_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let selected = self.selected_point.clone()?;
        let badge_color = category_color(selected.category);
        let has_media = self.has_media_columns();

        let mut details = vec![crate::localization::format(
            "lance.observatory.selected_point_coords",
            &[
                ("x", &crate::localization::decimal(selected.x, 3)),
                ("y", &crate::localization::decimal(selected.y, 3)),
            ],
        )];
        if let Some(norm) = selected.norm {
            details.push(crate::localization::format(
                "lance.observatory.selected_point_norm",
                &[("norm", &crate::localization::decimal(norm, 3))],
            ));
        }
        if let Some(displacement) = selected.displacement {
            details.push(crate::localization::format(
                "lance.observatory.selected_point_displacement",
                &[(
                    "displacement",
                    &crate::localization::decimal(f64::from(displacement), 3),
                )],
            ));
        }
        if let Some(partner_id) = &selected.duplicate_partner_id {
            details.push(crate::localization::format(
                "lance.observatory.selected_point_duplicate_partner",
                &[("partner_id", partner_id)],
            ));
        }

        let detective_payload = build_detective_handoff(&selected, &self.form);
        let inspect_id = selected.row_id.clone();
        let inspect_col = detective_payload.id_column.clone();
        let media_id = selected.row_id.clone();
        let media_col = detective_payload.id_column.clone();

        Some(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(Theme::scaled(8.0)))
                .px(px(Theme::scaled(10.0)))
                .py(px(Theme::scaled(6.0)))
                .bg(Theme::panel_bg())
                .border_1()
                .border_color(Theme::border())
                .rounded(px(Theme::scaled(4.0)))
                .child(
                    div()
                        .px(px(Theme::scaled(6.0)))
                        .py(px(Theme::scaled(1.0)))
                        .rounded(px(Theme::scaled(3.0)))
                        .bg(badge_color.opacity(0.16))
                        .border_1()
                        .border_color(badge_color)
                        .text_size(px(Theme::font_size_ratio(0.8)))
                        .text_color(badge_color)
                        .child(crate::localization::text(selected.category.label_key())),
                )
                .child(
                    div()
                        .text_size(px(Theme::font_size_ratio(0.85)))
                        .text_color(Theme::text())
                        .child(crate::localization::format(
                            "lance.observatory.selected_point_id",
                            &[("id", &selected.row_id)],
                        )),
                )
                .child(
                    div()
                        .text_size(px(Theme::font_size_ratio(0.82)))
                        .text_color(Theme::text_dim())
                        .child(details.join(" · ")),
                )
                .child(
                    Button::new("observatory-inspect-in-data")
                        .label(crate::localization::text(
                            "lance.observatory.inspect_in_data_button",
                        ))
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(ObservatoryEvent::InspectInData {
                                row_id: inspect_id.clone(),
                                id_column: inspect_col.clone(),
                            });
                        })),
                )
                .when(has_media, |row| {
                    row.child(
                        Button::new("observatory-open-in-media")
                            .label(crate::localization::text(
                                "lance.observatory.open_in_media_button",
                            ))
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(ObservatoryEvent::OpenInMedia {
                                    row_id: media_id.clone(),
                                    id_column: media_col.clone(),
                                });
                            })),
                    )
                })
                .child(
                    Button::new("observatory-send-to-detective")
                        .primary()
                        .label(crate::localization::text(
                            "lance.observatory.send_to_detective_button",
                        ))
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(ObservatoryEvent::SendToDetective {
                                row_id: detective_payload.row_id.clone(),
                                id_column: detective_payload.id_column.clone(),
                                vector_column: detective_payload.vector_column.clone(),
                                query_vector: detective_payload.query_vector.clone(),
                            });
                        })),
                )
                .child(
                    Button::new("observatory-dismiss-point")
                        .ghost()
                        .label(crate::localization::text(
                            "lance.observatory.dismiss_point_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.selected_point = None;
                            cx.notify();
                        })),
                )
                .into_any_element(),
        )
    }

    fn render_query_overlay_bar(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.query_overlay_operation.is_active();
        let overlay = self.query_overlay.clone();
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(Theme::scaled(8.0)))
            .child(
                gpui_component::input::Input::new(&self.query_overlay_input)
                    .w(px(Theme::scaled(280.0))),
            )
            .child(
                Button::new("observatory-project-query")
                    .disabled_why(reason(busy, "lance.disabled_reason.busy"))
                    .label(crate::localization::text(
                        "lance.observatory.project_query_button",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| this.project_query_overlay(cx))),
            )
            .when(overlay.is_some(), |row| {
                let ov = overlay.as_ref().unwrap();
                let missed = ov.exact_only_ids.len();
                row.child(
                    Button::new("observatory-clear-query-overlay")
                        .label(crate::localization::text(
                            "lance.observatory.clear_overlay_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.clear_query_overlay(cx))),
                )
                .when(missed > 0, |row| {
                    row.child(
                        Button::new("observatory-select-missed")
                            .label(crate::localization::format(
                                "lance.observatory.select_missed_button",
                                &[("count", &missed.to_string())],
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.select_missed_neighbors(cx);
                            })),
                    )
                })
                .child(note(crate::localization::format(
                    "lance.observatory.query_overlay_summary",
                    &[
                        ("both", &ov.both_ids.len().to_string()),
                        ("exact_only", &missed.to_string()),
                        ("ann_only", &ov.ann_only_ids.len().to_string()),
                    ],
                )))
            })
            .children(self.query_overlay_error.clone().map(|err| {
                div()
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .text_color(Theme::error())
                    .child(err)
                    .into_any_element()
            }))
            .into_any_element()
    }

    fn project_query_overlay(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let Some(pca) = self.report.as_ref().and_then(|r| r.pca.clone()) else {
            return;
        };
        let Some(vector_column) = self.form.vector_column.clone() else {
            return;
        };
        let vector = match crate::lance::model::parse_query_vector(
            &self.query_overlay_text,
            Some(pca.dimensions),
        ) {
            Ok(v) => v,
            Err(_) => {
                self.query_overlay_error = Some(crate::localization::format(
                    "lance.observatory.query_overlay_invalid_vector",
                    &[("dimensions", &pca.dimensions.to_string())],
                ));
                cx.notify();
                return;
            }
        };
        self.query_overlay_error = None;
        let table = self.table.clone();
        let version = self.version;
        let id_column = self.form.id_column.clone();
        let Some((op_id, cancellation)) = self.query_overlay_operation.begin() else {
            return;
        };
        let query_vector = vector.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = crate::tokio_handle()
                .spawn(async move {
                    backend
                        .query_overlay(
                            table,
                            version,
                            vector_column,
                            id_column,
                            sqlly_lance::DistanceMetric::L2,
                            vector,
                            10,
                            pca,
                            cancellation,
                        )
                        .await
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if !this.query_overlay_operation.succeed(op_id) {
                    return;
                }
                match result {
                    Ok(Ok(overlay)) => {
                        this.query_overlay = Some(overlay);
                        this.query_overlay_vector = Some(query_vector);
                        this.query_overlay_error = None;
                        this.scatter_points_cache = None;
                    }
                    Ok(Err(error)) => {
                        this.query_overlay_error = Some(format!("{error:?}"));
                    }
                    Err(error) => {
                        this.query_overlay_error = Some(error.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn clear_query_overlay(&mut self, cx: &mut Context<Self>) {
        self.query_overlay = None;
        self.query_overlay_vector = None;
        self.query_overlay_error = None;
        self.scatter_points_cache = None;
        cx.notify();
    }

    fn select_missed_neighbors(&mut self, cx: &mut Context<Self>) {
        let Some(overlay) = &self.query_overlay else {
            return;
        };
        self.selected_ids = overlay.exact_only_ids.clone();
        self.scatter_points_cache = None;
        self.rebuild_points_grid(cx);
        cx.notify();
    }
}

/// The note under the scatter heading when the points do not spread over
/// both axes, so a line or a single dot is not mistaken for a broken plot.
pub(super) fn spread_note_key(spread: ScatterSpread) -> Option<&'static str> {
    match spread {
        ScatterSpread::Plane => None,
        ScatterSpread::Line => Some("lance.observatory.scatter_flat_pc2"),
        ScatterSpread::Point => Some("lance.observatory.scatter_single_point"),
    }
}

pub(super) fn legend_row(entry: &LegendEntry) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(Theme::scaled(6.0)))
        .child(
            div()
                .size(px(Theme::scaled(10.0)))
                .rounded_full()
                .bg(entry.color),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(Theme::font_size_ratio(0.85)))
                .child(entry.label.clone()),
        )
        .child(
            div()
                .text_size(px(Theme::font_size_ratio(0.85)))
                .text_color(Theme::text_dim())
                .child(crate::localization::count(entry.count)),
        )
        .into_any_element()
}

pub(super) fn scatter_layout(bounds: Bounds<Pixels>) -> ScatterLayout {
    let inset = Theme::scaled(10.0);
    // The PC1 axis label sits under the plot, inside the canvas.
    let label_band = axis_label_band(axis_font_size(), Theme::scaled_exact(1.0));
    ScatterLayout {
        origin_x: f32::from(bounds.origin.x) + inset,
        origin_y: f32::from(bounds.origin.y) + inset,
        width: (f32::from(bounds.size.width) - 2.0 * inset).max(1.0),
        height: (f32::from(bounds.size.height) - inset - label_band).max(1.0),
    }
}

fn axis_font_size() -> f32 {
    Theme::scaled_exact(11.0)
}

/// Room under the plot for the x-axis label: a gap, one text line, a gap.
pub(super) fn axis_label_band(font_size: f32, unit: f32) -> f32 {
    2.0 * unit + font_size * 1.3 + 4.0 * unit
}

fn paint_arrow(window: &mut Window, from: (f32, f32), to: (f32, f32), color: Hsla) {
    let dx = to.0 - from.0;
    let dy = to.1 - from.1;
    let len = dx.hypot(dy);
    if len <= f32::EPSILON {
        return;
    }
    let stroke = Theme::scaled_exact(1.5);
    paint_line(window, from, to, color, stroke);
    let head = Theme::scaled_exact(6.0);
    if len > head {
        let ux = dx / len;
        let uy = dy / len;
        let cos_a = 0.88_f32; // ~28 degrees
        let sin_a = 0.47_f32;
        let left = (
            to.0 - head * (ux * cos_a - uy * sin_a),
            to.1 - head * (uy * cos_a + ux * sin_a),
        );
        let right = (
            to.0 - head * (ux * cos_a + uy * sin_a),
            to.1 - head * (uy * cos_a - ux * sin_a),
        );
        paint_line(window, to, left, color, stroke);
        paint_line(window, to, right, color, stroke);
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn paint_scatter(
    bounds: Bounds<Pixels>,
    points: &[ScatterPoint],
    version_overlay: Option<&[ProjectedOverlayPoint]>,
    query_plane: Option<PlanePoint>,
    selected_point: Option<&SelectedScatterPoint>,
    lasso: &Lasso,
    window: &mut Window,
    cx: &mut App,
) {
    window.paint_quad(fill(bounds, Theme::panel_bg()));
    let layout = scatter_layout(bounds);
    for step in 1u8..4 {
        let x = layout.origin_x + layout.width * f32::from(step) / 4.0;
        paint_line(
            window,
            (x, layout.origin_y),
            (x, layout.origin_y + layout.height),
            Theme::border(),
            1.0,
        );
        let y = layout.origin_y + layout.height * f32::from(step) / 4.0;
        paint_line(
            window,
            (layout.origin_x, y),
            (layout.origin_x + layout.width, y),
            Theme::border(),
            1.0,
        );
    }
    window.paint_quad(outline(
        Bounds::new(
            point(px(layout.origin_x), px(layout.origin_y)),
            size(px(layout.width), px(layout.height)),
        ),
        Theme::border(),
        BorderStyle::Solid,
    ));
    let radius = Theme::scaled(4.0);
    if let Some(overlay_points) = version_overlay {
        // 1. Unchanged and removed points first so displacement vectors stay legible.
        for entry in overlay_points {
            let color = version_overlay_color(entry.color_role);
            match entry.status {
                VersionPointStatus::Unchanged => {
                    let (x, y) = layout.window(entry.from_plane);
                    let r = Theme::scaled(3.0);
                    let marker =
                        Bounds::new(point(px(x - r), px(y - r)), size(px(r * 2.0), px(r * 2.0)));
                    window.paint_quad(gpui::quad(
                        marker,
                        px(r),
                        color.opacity(0.45),
                        px(1.0),
                        color.opacity(0.65),
                        BorderStyle::Solid,
                    ));
                }
                VersionPointStatus::OnlyInBase => {
                    let (x, y) = layout.window(entry.from_plane);
                    let marker = Bounds::new(
                        point(px(x - radius), px(y - radius)),
                        size(px(radius * 2.0), px(radius * 2.0)),
                    );
                    window.paint_quad(gpui::quad(
                        marker,
                        px(radius),
                        color.opacity(0.28),
                        px(1.5),
                        color,
                        BorderStyle::Solid,
                    ));
                }
                VersionPointStatus::Moved | VersionPointStatus::OnlyInCompare => {}
            }
        }
        // 2. Displacement vectors (Version A -> Version B) for moved points.
        let moved_color = version_overlay_color(VersionOverlayColorRole::Moved);
        for entry in overlay_points
            .iter()
            .filter(|e| e.status == VersionPointStatus::Moved)
        {
            let from = layout.window(entry.from_plane);
            let origin_r = Theme::scaled(2.5);
            let origin_marker = Bounds::new(
                point(px(from.0 - origin_r), px(from.1 - origin_r)),
                size(px(origin_r * 2.0), px(origin_r * 2.0)),
            );
            window.paint_quad(gpui::quad(
                origin_marker,
                px(origin_r),
                moved_color.opacity(0.35),
                px(1.0),
                moved_color.opacity(0.75),
                BorderStyle::Solid,
            ));
            if let Some(to_plane) = entry.to_plane {
                let to = layout.window(to_plane);
                paint_arrow(window, from, to, moved_color.opacity(0.85));
                let dest_marker = Bounds::new(
                    point(px(to.0 - radius), px(to.1 - radius)),
                    size(px(radius * 2.0), px(radius * 2.0)),
                );
                window.paint_quad(gpui::quad(
                    dest_marker,
                    px(radius),
                    moved_color,
                    px(1.0),
                    Theme::text(),
                    BorderStyle::Solid,
                ));
            }
        }
        // 3. Points added in Version B.
        let added_color = version_overlay_color(VersionOverlayColorRole::Added);
        for entry in overlay_points
            .iter()
            .filter(|e| e.status == VersionPointStatus::OnlyInCompare)
        {
            let (x, y) = layout.window(entry.to_plane.unwrap_or(entry.from_plane));
            let marker = Bounds::new(
                point(px(x - radius), px(y - radius)),
                size(px(radius * 2.0), px(radius * 2.0)),
            );
            window.paint_quad(gpui::quad(
                marker,
                px(radius),
                added_color,
                px(1.0),
                Theme::text(),
                BorderStyle::Solid,
            ));
        }
    } else {
        // Selected points are solid discs with a text-colored ring; points
        // outside the lasso fade to a faint dot when a selection exists.
        for entry in points {
            let (x, y) = layout.window(entry.plane);
            let marker = Bounds::new(
                point(px(x - radius), px(y - radius)),
                size(px(radius * 2.0), px(radius * 2.0)),
            );
            let fill_color = if entry.selected {
                entry.color
            } else {
                entry.color.opacity(0.18)
            };
            let border_color = if entry.selected {
                Theme::text()
            } else {
                entry.color.opacity(0.5)
            };
            window.paint_quad(gpui::quad(
                marker,
                px(radius),
                fill_color,
                px(1.0),
                border_color,
                BorderStyle::Solid,
            ));
            if entry.overlay != OverlayRole::None {
                let ring_radius = radius + Theme::scaled(3.5);
                let ring_color = match entry.overlay {
                    OverlayRole::Both => Theme::success(),
                    OverlayRole::ExactOnly => Theme::error(),
                    OverlayRole::AnnOnly => Theme::accent(),
                    OverlayRole::None => unreachable!(),
                };
                let ring = Bounds::new(
                    point(px(x - ring_radius), px(y - ring_radius)),
                    size(px(ring_radius * 2.0), px(ring_radius * 2.0)),
                );
                window.paint_quad(gpui::quad(
                    ring,
                    px(ring_radius),
                    ring_color.opacity(0.18),
                    px(2.0),
                    ring_color,
                    BorderStyle::Solid,
                ));
            }
        }
    }
    if let Some(q_plane) = query_plane {
        let (qx, qy) = layout.window(q_plane);
        let arm = Theme::scaled(9.0);
        let accent = Theme::accent();
        paint_line(window, (qx - arm, qy), (qx + arm, qy), accent, 2.0);
        paint_line(window, (qx, qy - arm), (qx, qy + arm), accent, 2.0);
        let q_radius = Theme::scaled(5.0);
        let q_marker = Bounds::new(
            point(px(qx - q_radius), px(qy - q_radius)),
            size(px(q_radius * 2.0), px(q_radius * 2.0)),
        );
        window.paint_quad(gpui::quad(
            q_marker,
            px(q_radius),
            accent,
            px(1.5),
            Theme::text(),
            BorderStyle::Solid,
        ));
    }
    if let Some(selected) = selected_point {
        let (sx, sy) = layout.window(selected.plane);
        let accent = Theme::accent();
        let outer_r = radius + Theme::scaled(4.5);
        let outer = Bounds::new(
            point(px(sx - outer_r), px(sy - outer_r)),
            size(px(outer_r * 2.0), px(outer_r * 2.0)),
        );
        window.paint_quad(gpui::quad(
            outer,
            px(outer_r),
            accent.opacity(0.18),
            px(2.0),
            accent,
            BorderStyle::Solid,
        ));
        let inner_r = radius + Theme::scaled(1.5);
        let inner = Bounds::new(
            point(px(sx - inner_r), px(sy - inner_r)),
            size(px(inner_r * 2.0), px(inner_r * 2.0)),
        );
        window.paint_quad(gpui::quad(
            inner,
            px(inner_r),
            gpui::transparent_black(),
            px(1.5),
            Theme::text(),
            BorderStyle::Solid,
        ));
    }
    if lasso.vertices.len() >= 2 {
        let mut path = gpui::PathBuilder::stroke(px(Theme::scaled_exact(1.5)));
        let (x, y) = layout.window(lasso.vertices[0]);
        path.move_to(point(px(x), px(y)));
        for vertex in &lasso.vertices[1..] {
            let (x, y) = layout.window(*vertex);
            path.line_to(point(px(x), px(y)));
        }
        if lasso.is_enclosing() {
            path.close();
        }
        if let Ok(path) = path.build() {
            window.paint_path(path, Theme::accent());
        }
    }
    let font_size = axis_font_size();
    // Right-aligned by its measured width, so a longer localized label is
    // not cut off at the canvas edge.
    let pc1 = shape_label(
        window,
        &crate::localization::text("lance.observatory.pc1"),
        font_size,
        Theme::text_dim(),
    );
    let _ = pc1.paint(
        point(
            px(layout.origin_x + layout.width - f32::from(pc1.width)),
            px(layout.origin_y + layout.height + Theme::scaled(2.0)),
        ),
        px(font_size * 1.3),
        TextAlign::Left,
        None,
        window,
        cx,
    );
    paint_label(
        window,
        cx,
        &crate::localization::text("lance.observatory.pc2"),
        (
            layout.origin_x + Theme::scaled(4.0),
            layout.origin_y + Theme::scaled(2.0),
        ),
        font_size,
        Theme::text_dim(),
    );
}

#[cfg(test)]
mod tests {
    use super::{ScatterSpread, axis_label_band, spread_note_key};

    #[test]
    fn only_a_degenerate_spread_gets_a_note() {
        assert_eq!(spread_note_key(ScatterSpread::Plane), None);
        for spread in [ScatterSpread::Line, ScatterSpread::Point] {
            let key = spread_note_key(spread).unwrap();
            assert!(
                !crate::localization::text(key).starts_with("lance."),
                "{key}"
            );
        }
    }

    #[test]
    fn the_axis_label_band_holds_a_whole_line() {
        for (font_size, unit) in [(11.0, 1.0), (13.75, 1.25), (22.0, 2.0)] {
            // The label is painted 2 units under the plot, one line tall.
            assert!(2.0 * unit + font_size * 1.3 < axis_label_band(font_size, unit));
        }
    }
}
