//! The Lineage section: the focus trail, the evidence-labeled edge list and
//! what is missing from the picture.

use super::*;

/// Content width from which Lineage shows both directions side by side.
pub(super) const LINEAGE_SPLIT_WIDTH: f32 = 880.0;

/// Docs page explaining lineage evidence and confidence words.
const LINEAGE_DOCS_URL: &str = "https://sqlly.app/docs/fabric-studio/lineage-and-runs#edges";

fn lineage_gap_key(gap: state::LineageGap) -> &'static str {
    use state::LineageGap as G;
    match gap {
        G::NotLoaded => "fabric_studio.lineage.gap_not_loaded",
        G::Loading => "fabric_studio.lineage.gap_loading",
        G::NoSampleDefinition => "fabric_studio.lineage.gap_no_sample",
        G::NoPermission => "fabric_studio.lineage.gap_no_permission",
        G::NotSupported => "fabric_studio.lineage.gap_not_supported",
        G::Failed => "fabric_studio.lineage.gap_failed",
    }
}

/// The row's evidence and any other kind that joins the same two items:
/// "Declared · Seen in a run".
fn evidence_label(row: &LineageRow) -> String {
    std::iter::once(row.edge.kind)
        .chain(row.also.iter().copied())
        .map(|k| t(edge_kind_key(k)))
        .collect::<Vec<_>>()
        .join(" \u{00b7} ")
}

fn edge_kind_key(k: EdgeKind) -> &'static str {
    match k {
        EdgeKind::Declared => "fabric_studio.lineage.edge_declared",
        EdgeKind::StaticReference => "fabric_studio.lineage.edge_static_reference",
        EdgeKind::ObservedExecution => "fabric_studio.lineage.edge_observed",
        EdgeKind::ShortcutTarget => "fabric_studio.lineage.edge_shortcut",
    }
}

/// Element-id offset for the confidence cell so it never shares an id with
/// its row.
const CONFIDENCE_ID_OFFSET: usize = 1 << 20;

/// One sentence on what evidence produces a confidence word.
fn confidence_tooltip_key(c: Confidence) -> Option<&'static str> {
    match c {
        Confidence::Observed => Some("fabric_studio.lineage.confidence_observed_tooltip"),
        Confidence::Declared => Some("fabric_studio.lineage.confidence_declared_tooltip"),
        Confidence::InferredFromCode => Some("fabric_studio.lineage.confidence_inferred_tooltip"),
        _ => None,
    }
}

fn confidence_key(c: Confidence) -> &'static str {
    match c {
        Confidence::Declared => "fabric_studio.lineage.confidence_declared",
        Confidence::InferredFromCode => "fabric_studio.lineage.confidence_inferred",
        Confidence::Observed => "fabric_studio.lineage.confidence_observed",
        Confidence::Candidate => "fabric_studio.lineage.confidence_candidate",
        Confidence::Unknown => "fabric_studio.lineage.confidence_unknown",
    }
}

impl FabricStudioView {
    /// Keeps the Lineage cursor row in view. Single-list mode puts the root
    /// row first.
    pub(super) fn scroll_lineage_to_cursor(&self) {
        let Some(key) = self.state.lineage_cursor.as_ref() else {
            self.lineage_scroll.scroll_to_item(0);
            return;
        };
        let Some(ix) = self.state.lineage_rows().iter().position(|r| &r.key == key) else {
            return;
        };
        let wide = self.content_width.get() >= Theme::scaled(LINEAGE_SPLIT_WIDTH);
        self.lineage_scroll.scroll_to_item(ix + usize::from(!wide));
    }

    pub(super) fn render_lineage(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(inv) = self.state.inventory.ready() else {
            return self.render_not_loaded(cx);
        };
        let Some(item) = self.state.selected_item() else {
            return self.render_center_state(
                AppIcon::PlanMap,
                t("fabric_studio.inspector.none_title"),
                t("fabric_studio.lineage.pick_item_body"),
                None,
            );
        };
        let wide = self.content_width.get() >= Theme::scaled(LINEAGE_SPLIT_WIDTH);
        let view = cx.entity().downgrade();
        let workspace_id = item.key.workspace_id.clone();
        let ws_total = inv.items_in(&workspace_id).count();
        let inspected = self
            .state
            .lineage
            .inspected
            .iter()
            .filter(|k| k.workspace_id == workspace_id)
            .count();
        let header = self
            .section_header(Section::Lineage, cx)
            .child(self.lineage_mode_switch(cx))
            .child(self.item_scope(item))
            .when(!wide, |d| {
                d.child(segmented_control(
                    "fabric-lineage-dir",
                    [
                        (Direction::Upstream, t("fabric_studio.lineage.upstream")),
                        (Direction::Downstream, t("fabric_studio.lineage.downstream")),
                    ],
                    self.state.lineage_direction,
                    move |d, _w, cx| {
                        let _ = view.update(cx, |this, cx| {
                            this.state.set_lineage_direction(d);
                            cx.notify();
                        });
                    },
                ))
            })
            .child(div().flex_1())
            .child({
                // The coverage line carries the caveat: an info button
                // beside it opens the note on how lineage is found.
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(s(2.0))
                    .text_color(Theme::text_dim())
                    .child(tf(
                        "fabric_studio.lineage.coverage",
                        &[
                            ("inspected", &inspected.min(ws_total).to_string()),
                            ("total", &ws_total.to_string()),
                        ],
                    ))
                    .child(
                        Button::new("fabric-lineage-copy-mermaid")
                            .small()
                            .outline()
                            .label(t("fabric_studio.lineage.copy_mermaid"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(inv) = this.state.inventory.ready() {
                                    let mmd = sqlly_fabric::surface_export::lineage_to_mermaid(
                                        &this.state.lineage,
                                        inv,
                                    );
                                    this.copy(mmd, "fabric_studio.notices.copied", cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("fabric-lineage-copy-json")
                            .small()
                            .outline()
                            .label(t("fabric_studio.lineage.copy_json"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(inv) = this.state.inventory.ready() {
                                    let json = sqlly_fabric::surface_export::lineage_to_json(
                                        &this.state.lineage,
                                        inv,
                                    );
                                    this.copy(json, "fabric_studio.notices.copied", cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("fabric-lineage-about")
                            .xsmall()
                            .ghost()
                            .icon(IconName::Info)
                            .selected(self.lineage_note_open)
                            .tooltip(t("fabric_studio.lineage.about_tooltip"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.lineage_note_open = !this.lineage_note_open;
                                cx.notify();
                            })),
                    )
            });

        let note = self.lineage_note_open.then(|| {
            div()
                .flex()
                .flex_col()
                .items_start()
                .gap(s(4.0))
                .px(s(16.0))
                .py(s(8.0))
                .border_b_1()
                .border_color(Theme::border())
                .child(
                    div()
                        .max_w(s(640.0))
                        .whitespace_normal()
                        .text_color(Theme::text_dim())
                        .child(t("fabric_studio.lineage.honesty_note")),
                )
                .child(
                    Button::new("fabric-lineage-docs")
                        .small()
                        .link()
                        .label(t("fabric_studio.lineage.how_found"))
                        .on_click(|_, _, cx| cx.open_url(LINEAGE_DOCS_URL)),
                )
        });

        let trail = self.render_lineage_trail(cx);

        let mut empty = false;
        let body: AnyElement = if wide {
            let mut column = |dir: Direction, id: &'static str, cx: &mut Context<Self>| {
                let rows = self.state.lineage_rows_for(dir);
                empty |= rows.is_empty();
                div()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(s(6.0))
                            .px(s(16.0))
                            .pt(s(10.0))
                            .pb(s(4.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(t(match dir {
                                Direction::Upstream => "fabric_studio.lineage.upstream",
                                Direction::Downstream => "fabric_studio.lineage.downstream",
                            }))
                            .child(
                                div()
                                    .font_weight(FontWeight::NORMAL)
                                    .text_color(Theme::text_dim())
                                    .child(rows.len().to_string()),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .child(self.render_lineage_list(item, dir, &rows, id, true, cx)),
                    )
            };
            let upstream = column(Direction::Upstream, "fabric-lineage-up", cx);
            let downstream = column(Direction::Downstream, "fabric-lineage-down", cx);
            let center = div()
                .w(s(200.0))
                .flex_none()
                .flex()
                .flex_col()
                .items_center()
                .pt(s(10.0))
                .px(s(16.0))
                .child(
                    // Plain centered header over a hairline: Operate
                    // surfaces carry no cards.
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(s(6.0))
                        .pt(s(12.0))
                        .pb(s(14.0))
                        .border_b_1()
                        .border_color(Theme::border())
                        .child(icon(item_icon(&item.item_type), Theme::text()))
                        .child(
                            div()
                                .w_full()
                                .text_center()
                                .font_weight(FontWeight::SEMIBOLD)
                                .whitespace_normal()
                                .child(item.display_name.clone()),
                        )
                        .child(
                            div()
                                .text_color(Theme::text_dim())
                                .child(item_type_label(&item.item_type)),
                        ),
                );
            div()
                .size_full()
                .flex()
                .flex_row()
                .child(upstream.border_r_1().border_color(Theme::border()))
                .child(center)
                .child(downstream.border_l_1().border_color(Theme::border()))
                .into_any_element()
        } else {
            let rows = self.state.lineage_rows();
            empty = rows.is_empty();
            self.render_lineage_list(
                item,
                self.state.lineage_direction,
                &rows,
                "fabric-lineage-row",
                false,
                cx,
            )
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .when_some(note, |d, n| d.child(n))
            .when_some(trail, |d, tr| d.child(tr))
            .child(div().flex_1().min_h_0().child(body))
            .when(empty || inspected < ws_total, |d| {
                d.child(self.render_lineage_gaps(&workspace_id, inv, cx))
            })
            .into_any_element()
    }

    /// The re-root trail above the list: Back to the previous item, then
    /// every earlier item as a breadcrumb, ending at the current one.
    fn render_lineage_trail(&self, cx: &mut Context<Self>) -> Option<Div> {
        let trail = self.state.lineage_trail();
        let previous = trail.last()?;
        let current = self.state.selected.as_ref()?;
        let back_tip = tf(
            "fabric_studio.lineage.back_tooltip",
            &[("shortcut", back_shortcut())],
        );
        let mut row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(s(4.0))
            .px(s(12.0))
            .py(s(4.0))
            .border_b_1()
            .border_color(Theme::border())
            .child(
                Button::new("fabric-lineage-back")
                    .xsmall()
                    .ghost()
                    .icon(Icon::empty().path(AppIcon::ChevronLeft.path()))
                    .label(tf(
                        "fabric_studio.lineage.back",
                        &[("item", self.item_name(previous).as_str())],
                    ))
                    .tooltip(back_tip)
                    .on_click(cx.listener(|this, _, window, cx| {
                        if this.state.lineage_back() {
                            window.focus(&this.focus_handle, cx);
                            this.scroll_lineage_to_cursor();
                            cx.notify();
                        }
                    })),
            )
            .child(div().w(s(8.0)));
        for (ix, key) in trail.iter().enumerate() {
            row = row
                .child(
                    Button::new(("fabric-lineage-crumb", ix))
                        .xsmall()
                        .ghost()
                        .label(self.item_name(key))
                        .tooltip(t("fabric_studio.lineage.crumb_tooltip"))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if this.state.lineage_back_to(ix) {
                                window.focus(&this.focus_handle, cx);
                                this.scroll_lineage_to_cursor();
                                cx.notify();
                            }
                        })),
                )
                .child(icon(AppIcon::ChevronRight, Theme::text_dim()));
        }
        Some(
            row.child(
                div()
                    .px(s(6.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(self.item_name(current)),
            ),
        )
    }

    /// Under an empty lineage: the items not inspected yet with why, and a
    /// button to load the definitions that can be read (live only; the
    /// sample says why it has none).
    fn render_lineage_gaps(
        &self,
        workspace_id: &str,
        inv: &Inventory,
        cx: &mut Context<Self>,
    ) -> Div {
        let gaps = self.state.lineage_gaps(workspace_id);
        let loadable = gaps
            .iter()
            .filter(|(_, g)| *g == state::LineageGap::NotLoaded)
            .count();
        let loading = gaps.iter().any(|(_, g)| *g == state::LineageGap::Loading);
        let sample = self.state.is_sample();
        let offer = sample || loadable > 0 || loading;
        let mut list = div()
            .id("fabric-lineage-gaps")
            .flex()
            .flex_col()
            .max_h(s(220.0))
            .overflow_y_scroll();
        for (key, gap) in &gaps {
            let glyph = inv
                .item(key)
                .map_or(AppIcon::Lock, |i| item_icon(&i.item_type));
            list = list.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(s(10.0))
                    .h(px(Theme::row_height()))
                    .child(icon(glyph, Theme::text_dim()))
                    .child(
                        div()
                            .flex_1()
                            .min_w(s(120.0))
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(self.item_name(key)),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .text_color(Theme::text_dim())
                            .child(t(lineage_gap_key(*gap))),
                    ),
            );
        }
        div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(s(6.0))
            .px(s(16.0))
            .py(s(10.0))
            .border_t_1()
            .border_color(Theme::border())
            .when(offer, |d| {
                let count = loadable.min(LINEAGE_LOAD_BUDGET).to_string();
                d.child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(s(8.0))
                        .child(primary_button(
                            Button::new("fabric-lineage-load")
                                .small()
                                .label(tf(
                                    "fabric_studio.lineage.load_remaining",
                                    &[("count", count.as_str())],
                                ))
                                .tooltip(tf(
                                    "fabric_studio.lineage.load_remaining_tooltip",
                                    &[("limit", LINEAGE_LOAD_BUDGET.to_string().as_str())],
                                ))
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.load_lineage_definitions(cx)),
                                ),
                            sample || loading || loadable == 0,
                        ))
                        .when(sample, |d| {
                            d.child(disabled_reason(t(
                                "fabric_studio.lineage.load_remaining_sample",
                            )))
                        })
                        .when_some(
                            self.state.progress.lineage.filter(|_| loading),
                            |d, (done, total)| {
                                d.child(disabled_reason(tf(
                                    "fabric_studio.lineage.loading_progress",
                                    &[
                                        ("done", done.to_string().as_str()),
                                        ("total", total.to_string().as_str()),
                                    ],
                                )))
                            },
                        ),
                )
            })
            .when(!gaps.is_empty(), |d| {
                d.child(
                    div()
                        .pt(s(2.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(Theme::text_dim())
                        .child(tf(
                            "fabric_studio.lineage.gaps_title",
                            &[("count", gaps.len().to_string().as_str())],
                        )),
                )
                .child(list)
            })
    }

    /// One direction of lineage: a header naming the columns, then the
    /// related items (with the selected item as a root row first when the
    /// list stands alone), or the empty state. `compact` is the side-by-side
    /// layout. The list of the current direction takes the keyboard cursor.
    fn render_lineage_list(
        &self,
        root: &Item,
        direction: Direction,
        rows: &[LineageRow],
        id: &'static str,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        const GUIDE_W: f32 = 20.0;
        let keyboard = direction == self.state.lineage_direction;
        let right_w = if compact { s(170.0) } else { s(220.0) };
        let mut list = div()
            .id(id)
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .pb(s(6.0))
            .overflow_y_scroll()
            .when(keyboard, |d| d.track_scroll(&self.lineage_scroll));
        // The item the list is about, at depth 0, so a lone list still says
        // whose lineage it is.
        if !compact {
            list = list.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(s(10.0))
                    .h(px(Theme::row_height()))
                    .px(s(16.0))
                    .child(icon(item_icon(&root.item_type), Theme::text()))
                    .child(
                        div()
                            .flex_1()
                            .min_w(s(120.0))
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(root.display_name.clone()),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .max_w(right_w)
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .text_color(Theme::text_dim())
                            .child(item_type_label(&root.item_type)),
                    ),
            );
        }
        if rows.is_empty() {
            let empty = self.render_pane_empty(
                t(match direction {
                    Direction::Upstream => "fabric_studio.lineage.none_upstream_title",
                    Direction::Downstream => "fabric_studio.lineage.none_downstream_title",
                }),
                t("fabric_studio.lineage.none_body"),
            );
            return list.child(empty).into_any_element();
        }
        let head = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(s(10.0))
            .h(px(Theme::row_height()))
            .px(s(16.0))
            .border_b_1()
            .border_color(Theme::border())
            .text_size(px(Theme::font_size_ratio(0.88)))
            .text_color(Theme::text_dim())
            .whitespace_nowrap()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(t("fabric_studio.lineage.col_item")),
            )
            .child(
                div()
                    .flex_shrink(1.0)
                    .min_w_0()
                    .max_w(right_w)
                    .overflow_hidden()
                    .text_ellipsis()
                    .child(t("fabric_studio.lineage.col_evidence")),
            );
        let closures = self.state.cycle_closures(direction, rows);
        let cursor = self.state.lineage_cursor.as_ref();
        for (ix, row) in rows.iter().enumerate() {
            let key = row.key.clone();
            let name = self.item_name(&row.key);
            let item_type = self.state.item(&row.key).map(|i| i.item_type.clone());
            let ring = keyboard && self.list_focused && cursor == Some(&row.key);
            let confidence = row.edge.kind.confidence();
            let row_tip = tf(
                "fabric_studio.lineage.row_tooltip",
                &[("item", name.as_str())],
            );
            let mut content = div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(s(10.0))
                        .h(px(Theme::row_height()))
                        .child(match &item_type {
                            Some(ty) => icon(item_icon(ty), Theme::text_dim()).into_any_element(),
                            None => icon(AppIcon::Lock, Theme::text_dim()).into_any_element(),
                        })
                        // The name keeps its room; the evidence column
                        // gives way (and ellipsizes) first.
                        .child(
                            div()
                                .flex_1()
                                .min_w(s(120.0))
                                .overflow_hidden()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .child(name),
                        )
                        .child(
                            div()
                                .id((id, ix + CONFIDENCE_ID_OFFSET))
                                .flex()
                                .flex_row()
                                .flex_shrink(1.0)
                                .min_w_0()
                                .max_w(right_w)
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .when_some(confidence_tooltip_key(confidence), |d, key| {
                                    d.tooltip(move |window, cx| {
                                        Tooltip::new(t(key)).build(window, cx)
                                    })
                                })
                                .child(
                                    div()
                                        .flex_none()
                                        .text_color(Theme::text())
                                        .child(evidence_label(row)),
                                )
                                // The confidence word only when it says more
                                // than the evidence ("Declared · Declared").
                                .when_some(
                                    Some(t(confidence_key(confidence)))
                                        .filter(|c| *c != t(edge_kind_key(row.edge.kind))),
                                    |d, c| {
                                        d.child(
                                            div()
                                                .min_w_0()
                                                .overflow_hidden()
                                                .text_ellipsis()
                                                .text_color(Theme::text_dim())
                                                .child(format!(" \u{00b7} {c}")),
                                        )
                                    },
                                ),
                        ),
                )
                .child(
                    div()
                        .pl(s(24.0))
                        .pb(s(4.0))
                        .font_family(mono())
                        .text_size(px(Theme::font_size_ratio(0.88)))
                        .text_color(Theme::text_dim())
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .child(row.edge.evidence.clone()),
                );
            // The loop closes here: a row of its own, one level in, naming
            // the item it leads back to.
            for (cix, (_, target)) in closures.iter().filter(|(at, _)| *at == ix).enumerate() {
                let target_name = self.item_name(target);
                let tip = tf(
                    "fabric_studio.lineage.cycle_tooltip",
                    &[("item", target_name.as_str())],
                );
                content = content.child(
                    div()
                        .id((id, ix * 8 + cix + 2 * CONFIDENCE_ID_OFFSET))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(s(10.0))
                        .h(px(Theme::row_height()))
                        .pl(s(GUIDE_W))
                        .text_color(Theme::text_dim())
                        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                        .child(
                            Icon::new(IconName::Undo2)
                                .size(px(Theme::inline_icon_size()))
                                .text_color(Theme::text_dim()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(s(120.0))
                                .overflow_hidden()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .child(tf(
                                    "fabric_studio.lineage.cycle_row",
                                    &[("item", target_name.as_str())],
                                )),
                        )
                        .child(
                            div()
                                .flex_none()
                                .child(t("fabric_studio.lineage.cycle_label")),
                        ),
                );
            }
            // One hairline guide per level above this row, so a parent's
            // evidence line never shares a column with its child's name.
            let mut entry = div()
                .id((id, ix))
                .flex()
                .flex_row()
                .pl(s(16.0))
                .pr(s(16.0))
                .border_1()
                .border_color(focus_ring(ring))
                .cursor_pointer()
                .hover(|st| st.bg(Theme::row_hover()))
                .tooltip(move |window, cx| Tooltip::new(row_tip.clone()).build(window, cx))
                .on_click(cx.listener(move |this, _, window, cx| {
                    window.focus(&this.focus_handle, cx);
                    if this.state.reroot_lineage(key.clone()) {
                        this.lineage_scroll.scroll_to_item(0);
                        cx.notify();
                    }
                }));
            for _ in 1..row.depth {
                entry = entry.child(
                    div()
                        .flex_none()
                        .w(s(GUIDE_W))
                        .flex()
                        .flex_row()
                        .child(div().ml(s(6.0)).w(px(1.0)).bg(Theme::border())),
                );
            }
            list = list.child(entry.child(content));
        }
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(head)
            .child(list)
            .into_any_element()
    }
}
