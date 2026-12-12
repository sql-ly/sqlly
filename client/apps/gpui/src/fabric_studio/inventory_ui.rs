//! The Workspaces section: the virtualised workspace and item list, the
//! workspaces that could not be listed, and the inspector beside it.

use super::*;

/// One row of the Workspaces list.
enum InventoryRow {
    /// A workspace (its position in the inventory) and how many of its
    /// items are listed.
    Heading {
        workspace: usize,
        count: usize,
    },
    Item(ResourceKey),
    /// The filter matches nothing.
    NoMatches,
    /// The workspaces that could not be listed, as one closing block.
    Failed,
}

/// The Workspaces list's rows for one inventory and filter.
pub(super) struct InventoryRows {
    /// (generation, inventory revision, filter).
    key: (u64, u64, String),
    rows: Vec<InventoryRow>,
}

fn op_key(op: Operation) -> &'static str {
    match op {
        Operation::ReadDefinition => "fabric_studio.capabilities.read_definition",
        Operation::ListJobs => "fabric_studio.capabilities.list_jobs",
        Operation::SqlQuery => "fabric_studio.capabilities.sql_query",
        Operation::OneLakeFiles => "fabric_studio.capabilities.onelake_files",
        Operation::KqlQuery => "fabric_studio.capabilities.kql_query",
    }
}

fn support_key(s: Support) -> &'static str {
    match s {
        Support::Supported => "fabric_studio.capabilities.supported",
        Support::NotSupported => "fabric_studio.capabilities.not_supported",
        Support::Unknown => "fabric_studio.capabilities.unknown",
    }
}

impl FabricStudioView {
    /// Keeps the selected Workspaces row in view.
    pub(super) fn scroll_inventory_to_selection(&self) {
        let Some(key) = self.state.selected.as_ref() else {
            return;
        };
        let rows = self.inventory_rows();
        if let Some(ix) = rows
            .rows
            .iter()
            .position(|r| matches!(r, InventoryRow::Item(k) if k == key))
        {
            self.inventory_list.scroll_to_reveal_item(ix);
        }
    }

    /// The Workspaces list as rows (workspace headings, their items, then
    /// the workspaces that could not be listed), worked out once per
    /// inventory or filter change. The list draws only the rows in view.
    fn inventory_rows(&self) -> Rc<InventoryRows> {
        let key = (
            self.generation,
            self.state.inv_rev,
            self.state.filter.clone(),
        );
        if let Some(rows) = self.inventory_rows.borrow().as_ref()
            && rows.key == key
        {
            return rows.clone();
        }
        let mut rows = Vec::new();
        if let Some(inv) = self.state.inventory.ready() {
            for (ws, items) in self.state.filtered_groups() {
                let at = inv
                    .workspaces
                    .iter()
                    .position(|w| std::ptr::eq(w, ws))
                    .unwrap_or_default();
                rows.push(InventoryRow::Heading {
                    workspace: at,
                    count: items.len(),
                });
                rows.extend(items.into_iter().map(|i| InventoryRow::Item(i.key.clone())));
            }
            if rows.is_empty() {
                rows.push(InventoryRow::NoMatches);
            }
            if !inv.failed_workspaces.is_empty() {
                rows.push(InventoryRow::Failed);
            }
        }
        let rows = Rc::new(InventoryRows { key, rows });
        self.inventory_list.reset(rows.rows.len());
        *self.inventory_rows.borrow_mut() = Some(rows.clone());
        rows
    }

    fn render_inventory_row(
        &self,
        rows: &InventoryRows,
        ix: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(inv) = self.state.inventory.ready() else {
            return div().into_any_element();
        };
        match rows.rows.get(ix) {
            Some(InventoryRow::Heading { workspace, count }) => {
                match inv.workspaces.get(*workspace) {
                    Some(ws) => self.render_inventory_heading(ws, *count),
                    None => div().into_any_element(),
                }
            }
            Some(InventoryRow::Item(key)) => match self.state.item(key) {
                Some(item) => self.render_inventory_item(item, ix, cx),
                None => div().into_any_element(),
            },
            Some(InventoryRow::NoMatches) => self.render_inventory_no_matches(cx),
            Some(InventoryRow::Failed) => self.render_failed_workspaces(inv, cx),
            None => div().into_any_element(),
        }
    }

    fn render_inventory_no_matches(&self, cx: &mut Context<Self>) -> AnyElement {
        let query = self.state.filter.trim().to_string();
        (div()
            .flex()
            .flex_col()
            .items_start()
            .gap(s(6.0))
            .px(s(16.0))
            .py(s(12.0))
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .whitespace_normal()
                    .text_color(Theme::text_dim())
                    .child(tf(
                        "fabric_studio.inventory.no_matches_query",
                        &[("query", query.as_str())],
                    )),
            )
            .child(
                Button::new("fabric-clear-filter")
                    .small()
                    .outline()
                    .label(t("fabric_studio.inventory.clear_filter"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.clear_filter(window, cx);
                    })),
            ))
        .into_any_element()
    }

    fn render_inventory_heading(&self, ws: &Workspace, count: usize) -> AnyElement {
        let (ws_name, env) = workspace_heading(ws);
        (div()
            .flex()
            .flex_row()
            .items_center()
            .gap(s(8.0))
            .px(s(12.0))
            .pt(s(10.0))
            .pb(s(4.0))
            .child(
                workspace_label(ws_name, env)
                    .flex_1()
                    .font_weight(FontWeight::SEMIBOLD),
            )
            .child(
                div()
                    .min_w(s(24.0))
                    .flex_none()
                    .text_right()
                    .font_family(mono())
                    .text_color(Theme::text_dim())
                    .child(count.to_string()),
            ))
        .into_any_element()
    }

    fn render_inventory_item(
        &self,
        item: &Item,
        row_ix: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let selected = self.state.selected.as_ref() == Some(&item.key);
        let ring = selected && self.list_focused;
        let key = item.key.clone();
        let dim = Theme::selection_fg(selected, Theme::text_dim());
        (div()
            .id(("fabric-item", row_ix))
            .flex()
            .flex_row()
            .items_center()
            .gap(s(8.0))
            .h(px(Theme::row_height()))
            .mx(s(4.0))
            .px(s(12.0))
            .rounded(s(4.0))
            .border_1()
            .border_color(focus_ring(ring))
            .cursor_pointer()
            .map(|d| selectable_row(d, selected))
            .on_click(cx.listener(move |this, _, window, cx| {
                window.focus(&this.focus_handle, cx);
                this.select_item(key.clone(), cx)
            }))
            .child(icon(item_icon(&item.item_type), dim))
            // The name keeps its width; the type label gives
            // way first when the list is narrow.
            .child(
                div()
                    .flex_grow_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_color(Theme::selection_fg(selected, Theme::text()))
                    .child(item.display_name.clone()),
            )
            .child(
                div()
                    .flex_shrink(1000.0)
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_color(dim)
                    .text_size(px(Theme::font_size_ratio(0.9)))
                    .child(item_type_label(&item.item_type)),
            ))
        .into_any_element()
    }

    fn render_failed_workspaces(&self, inv: &Inventory, cx: &mut Context<Self>) -> AnyElement {
        let mut failed = div()
            .px(s(12.0))
            .pt(s(12.0))
            .pb(s(8.0))
            .flex()
            .flex_col()
            .gap(s(2.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(s(6.0))
                    .text_color(Theme::text())
                    .child(icon(AppIcon::Lock, Theme::warning()))
                    .child(t("fabric_studio.inventory.failed_workspaces_title")),
            );
        for (ix, ws) in inv.failed_workspaces.iter().enumerate() {
            // Plain sentence first; then the service's status code,
            // never truncated, and the IDs shortened in the middle. The
            // copy button carries the full value for a support ticket.
            let mut ids = vec![middle_ellipsis(&ws.id, 8, 4)];
            if let Some(req) = &ws.request_id {
                ids.push(tf(
                    "fabric_studio.errors.request_id_line",
                    &[("request_id", middle_ellipsis(req, 8, 4).as_str())],
                ));
            }
            let copy_text = ws.request_id.clone().unwrap_or_else(|| ws.id.clone());
            let small_mono = || {
                div()
                    .font_family(mono())
                    .text_size(px(Theme::font_size_ratio(0.88)))
                    .text_color(Theme::text_dim())
            };
            failed = failed.child(
                div()
                    .pl(s(20.0))
                    .pt(s(4.0))
                    .flex()
                    .flex_col()
                    .gap(s(2.0))
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(Theme::text())
                            .child(ws.name.clone()),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(Theme::text())
                            .child(format!(
                                "{} {}",
                                t(listing_failure_key(ws.kind)),
                                t("fabric_studio.inventory.failed_workspace_sentence")
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(s(6.0))
                            .min_w_0()
                            .when_some(ws.code.clone(), |d, code| {
                                d.child(small_mono().flex_none().child(code))
                            })
                            .child(
                                small_mono()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .child(ids.join(" \u{00b7} ")),
                            )
                            .child(
                                Button::new(("fabric-failed-ws-copy", ix))
                                    .xsmall()
                                    .ghost()
                                    .icon(Icon::empty().path(AppIcon::Copy.path()))
                                    .tooltip(if ws.request_id.is_some() {
                                        t("fabric_studio.errors.copy_request_id")
                                    } else {
                                        t("fabric_studio.inventory.copy_workspace_id")
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.copy(
                                            copy_text.clone(),
                                            "fabric_studio.notices.copied",
                                            cx,
                                        )
                                    })),
                            ),
                    ),
            );
        }
        failed.into_any_element()
    }

    pub(super) fn render_inventory(&self, inv: &Inventory, cx: &mut Context<Self>) -> AnyElement {
        let rows = self.inventory_rows();
        let list = div().flex_1().min_h_0().py(s(4.0)).child(
            gpui::list(
                self.inventory_list.clone(),
                cx.processor(move |this, ix: usize, _window, cx| {
                    this.render_inventory_row(&rows, ix, cx)
                }),
            )
            .size_full(),
        );

        let header = self
            .section_header(Section::Inventory, cx)
            .child(
                div()
                    .w(s(320.0))
                    .min_w(s(160.0))
                    .flex_shrink_1()
                    .child(Input::new(&self.filter_input).small().cleanable(true)),
            )
            .child(div().flex_1())
            // Export always copies every item; with a filter on, the label
            // says so instead of implying the filtered list.
            .child(div().text_color(Theme::text_dim()).child(
                if self.state.filter.trim().is_empty() {
                    t("fabric_studio.inventory.export_label")
                } else {
                    tf(
                        "fabric_studio.inventory.export_label_all",
                        &[("count", &inv.items.len().to_string())],
                    )
                },
            ))
            .child(
                Button::new("fabric-export-csv")
                    .small()
                    .outline()
                    .label(t("fabric_studio.inventory.export_csv"))
                    .on_click(cx.listener(|this, _, _, cx| this.export(ExportFormat::Csv, cx))),
            )
            .child(
                Button::new("fabric-export-md")
                    .small()
                    .outline()
                    .label(t("fabric_studio.inventory.export_markdown"))
                    .on_click(
                        cx.listener(|this, _, _, cx| this.export(ExportFormat::Markdown, cx)),
                    ),
            )
            .child(
                Button::new("fabric-export-json")
                    .small()
                    .outline()
                    .label(t("fabric_studio.inventory.export_json"))
                    .on_click(cx.listener(|this, _, _, cx| this.export(ExportFormat::Json, cx))),
            );

        let left = div()
            .w(relative(0.42))
            .min_w(s(280.0))
            .flex_none()
            .flex()
            .flex_col()
            .border_r_1()
            .border_color(Theme::border())
            .child(list);

        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_row()
                    .child(left)
                    .child(
                        div()
                            .id("fabric-inspector")
                            .flex_1()
                            .min_w_0()
                            .overflow_y_scroll()
                            .child(self.render_inspector(inv, cx)),
                    ),
            )
            .into_any_element()
    }

    fn render_inspector(&self, inv: &Inventory, cx: &mut Context<Self>) -> AnyElement {
        let Some(item) = self.state.selected_item() else {
            return self.render_center_state(
                AppIcon::Inspect,
                t("fabric_studio.inspector.none_title"),
                t("fabric_studio.inspector.none_body"),
                None,
            );
        };
        let ws_name = inv
            .workspace(&item.key.workspace_id)
            .map(workspace_title)
            .unwrap_or_default();
        let source = source_label(inv.source);
        let def_missing = self.state.sample_definition_missing(item);
        let stacked = self.inspector_narrow();
        // The table states documented support only; why an action is off
        // lives in that action's tooltip.
        let cap_row = |label: String, value: String, strong: bool| {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(s(12.0))
                .min_w_0()
                .h(px(Theme::row_height()))
                .child(
                    div()
                        .w(s(132.0))
                        .flex_shrink_1()
                        .min_w_0()
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .text_color(Theme::text_dim())
                        .child(label),
                )
                .child(
                    div()
                        .flex_none()
                        .text_color(if strong {
                            Theme::text()
                        } else {
                            Theme::text_dim()
                        })
                        .child(value),
                )
        };
        let mut caps = div().flex().flex_col();
        for op in Operation::ALL {
            let support = documented_support(&item.item_type, op);
            caps = caps.child(cap_row(
                t(op_key(op)),
                t(support_key(support)),
                support == Support::Supported,
            ));
        }
        let portal = sqlly_fabric::portal_workspace_url(&item.key.workspace_id);
        // Directly under the title, so it sits in the same place for every
        // item; the way out to Fabric closes the row as a quiet link.
        let actions =
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(s(6.0))
                .child(
                    Button::new("fabric-insp-definition")
                        .small()
                        .outline()
                        .disabled(def_missing)
                        .label(t("fabric_studio.inspector.view_definition"))
                        .when(def_missing, |b| {
                            b.tooltip(t("fabric_studio.inspector.no_sample_definition_hint"))
                        })
                        .on_click(cx.listener(|this, _, _, cx| this.view_definition(cx))),
                )
                .child(
                    Button::new("fabric-insp-runs")
                        .small()
                        .outline()
                        .label(t("fabric_studio.inspector.run_history"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.jump_from_inspector(Section::Runs, cx)
                        })),
                )
                .child(
                    Button::new("fabric-insp-lineage")
                        .small()
                        .outline()
                        .label(t("fabric_studio.inspector.lineage"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.jump_from_inspector(Section::Lineage, cx)
                        })),
                )
                .children(self.endpoint_buttons(item, cx))
                .child(div().flex_1())
                .child(
                    Button::new("fabric-insp-portal")
                        .small()
                        .ghost()
                        .icon(Icon::new(IconName::ExternalLink))
                        .label(t("fabric_studio.inspector.open_portal"))
                        .on_click(move |_, _, cx| cx.open_url(&portal)),
                );

        div()
            .flex()
            .flex_col()
            .gap(s(16.0))
            .p(s(20.0))
            .max_w(s(760.0))
            .min_w_0()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(s(10.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(s(10.0))
                            .min_w_0()
                            .child(
                                icon(item_icon(&item.item_type), Theme::text_dim()).size(s(18.0)),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .text_size(px(Theme::font_size() * 1.15))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(Theme::text())
                                    .child(item.display_name.clone()),
                            ),
                    )
                    .child(actions)
                    .children(self.endpoint_status_line(item)),
            )
            .when_some(
                item.description.clone().filter(|d| !d.is_empty()),
                |d, desc| {
                    d.child(
                        div()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(Theme::text_dim())
                            .child(desc),
                    )
                },
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .child(self.fact_row_layout(
                        t("fabric_studio.inspector.type"),
                        item_type_label(&item.item_type),
                        false,
                        None,
                        stacked,
                        cx,
                    ))
                    .child(self.fact_row_layout(
                        t("fabric_studio.inspector.item_id"),
                        item.key.item_id.clone(),
                        true,
                        Some("fabric-copy-item-id"),
                        stacked,
                        cx,
                    ))
                    .child(self.fact_row_layout(
                        t("fabric_studio.inspector.workspace"),
                        ws_name,
                        false,
                        None,
                        stacked,
                        cx,
                    ))
                    .children(self.render_stage_fact(item, stacked, cx))
                    .child(self.fact_row_layout(
                        t("fabric_studio.inspector.workspace_id"),
                        item.key.workspace_id.clone(),
                        true,
                        Some("fabric-copy-ws-id"),
                        stacked,
                        cx,
                    ))
                    .child(self.fact_row_layout(
                        t("fabric_studio.inspector.source"),
                        tf(
                            "fabric_studio.inspector.source_value",
                            &[("source", source.as_str()), ("time", &utc(inv.observed_at))],
                        ),
                        false,
                        None,
                        stacked,
                        cx,
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(s(4.0))
                    .min_w_0()
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(t("fabric_studio.inspector.capabilities_title")),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(Theme::text_dim())
                            .child(t("fabric_studio.inspector.capabilities_note")),
                    )
                    .child(caps),
            )
            .children(self.render_env_findings(
                t("fabric_studio.environments.inspector_findings_title"),
                &self.state.item_env_findings(&item.key),
                &[],
            ))
            .into_any_element()
    }

    /// Whether the inspector beside the Workspaces list is narrower than a
    /// label column plus a full GUID: its facts then stack. Measured from
    /// the section width of the last paint (unknown on the first frame).
    fn inspector_narrow(&self) -> bool {
        let section = self.content_width.get();
        if section <= 0.0 {
            return false;
        }
        let list = (section * 0.42).max(Theme::scaled(280.0));
        section - list < Theme::scaled(560.0)
    }
}
