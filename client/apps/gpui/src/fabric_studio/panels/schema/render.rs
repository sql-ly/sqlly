//! Drawing of the Schema section: one bar to pick the warehouse, a view
//! switch, and for each view its controls, notes, grid and script.

use gpui_component::checkbox::Checkbox;
use gpui_component::input::Textarea;
use sqlly_core::ResultColumn;

use super::view::{Line, Output, ReadProblem, copy_script, origin_word, read_problem};
use super::*;

/// Grid rows on show before the grid scrolls by itself.
const GRID_ROWS: usize = 14;
/// Script lines on show; the whole script goes to the tab or clipboard.
const PREVIEW_LINES: usize = 200;

impl FabricStudioView {
    pub(in crate::fabric_studio) fn render_schema(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.sync_schema_items(window, cx);
        self.sync_schema_objects(window, cx);
        let panel = &self.panels.schema;
        let view = panel.view;
        let this = cx.entity();
        let header = self
            .section_header(Section::Schema, cx)
            .when(view.reads_item(), |d| {
                d.child(
                    div().w(s(300.0)).child(
                        Select::new(&panel.item_select)
                            .small()
                            .placeholder(t("fabric_studio.schema.pick_item")),
                    ),
                )
                .child(
                    Button::new("fabric-schema-refresh")
                        .small()
                        .outline()
                        .disabled(panel.source.is_none())
                        .label(t("fabric_studio.schema.read_again"))
                        .on_click(cx.listener(|this, _, _, cx| this.reload_schema(cx))),
                )
            });
        let switch = div()
            .id("fabric-schema-views")
            .overflow_x_scroll()
            .flex_none()
            .px(s(16.0))
            .py(s(8.0))
            .child(segmented_control(
                "fabric-schema-view",
                View::ALL.map(|v| (v, t(v.label_key()))),
                view,
                move |v, _w, app| this.update(app, |this, cx| this.set_schema_view(v, cx)),
            ));
        let body = if view.reads_item() {
            match self.render_schema_wait(cx) {
                Some(wait) => wait,
                None => self.render_schema_view(cx),
            }
        } else {
            self.render_schema_view(cx)
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(switch)
            .child(
                div()
                    .id("fabric-schema-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(body),
            )
            .into_any_element()
    }

    /// Warehouses and SQL endpoints of the loaded workspaces. A SQL database
    /// is left out: it is SQL Server, and the usual tools already fit it.
    fn sync_schema_items(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let sig = (self.generation, self.state.inv_rev);
        if self.panels.schema.items_sig == Some(sig) {
            return;
        }
        let mut found: Vec<(String, ResourceKey)> = Vec::new();
        if let Some(inv) = self.state.inventory.ready() {
            for ws in &inv.workspaces {
                for item in inv.items_in(&ws.id) {
                    if matches!(
                        item.item_type,
                        ItemType::Warehouse | ItemType::SqlEndpoint | ItemType::MirroredDatabase
                    ) {
                        found.push((
                            format!("{} · {}", item.display_name, ws.display_name),
                            item.key.clone(),
                        ));
                    }
                }
            }
        }
        found.sort();
        let (names, keys): (Vec<String>, Vec<ResourceKey>) = found.into_iter().unzip();
        let panel = &mut self.panels.schema;
        panel.items_sig = Some(sig);
        panel.items = keys;
        for (select, side) in [
            (panel.item_select.clone(), Side::Source),
            (panel.target_select.clone(), Side::Target),
        ] {
            let chosen = panel
                .side(side)
                .and_then(|r| panel.items.iter().position(|k| *k == r.key));
            let names = names.clone();
            select.update(cx, |select, cx| {
                select.set_items(names, window, cx);
                select.set_selected_index(chosen.map(gpui_component::IndexPath::new), window, cx);
            });
        }
    }

    fn sync_schema_objects(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let panel = &mut self.panels.schema;
        if !std::mem::take(&mut panel.objects_dirty) {
            return;
        }
        panel.list_objects();
        let names: Vec<String> = panel.objects.iter().map(NotePath::label).collect();
        let chosen = panel
            .object
            .as_ref()
            .and_then(|o| panel.objects.iter().position(|p| p == o));
        // An object the new read no longer has is kept as chosen by nobody.
        if chosen.is_none() && !panel.objects.is_empty() {
            panel.object = None;
        }
        panel.object_select.clone().update(cx, |select, cx| {
            select.set_items(names, window, cx);
            select.set_selected_index(chosen.map(gpui_component::IndexPath::new), window, cx);
        });
    }

    /// What stands in for a view until its catalog is there.
    fn render_schema_wait(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let panel = &self.panels.schema;
        if panel.items.is_empty() {
            return Some(self.render_pane_empty(
                t("fabric_studio.schema.no_items_title"),
                t("fabric_studio.schema.no_items_body"),
            ));
        }
        let Some(reading) = &panel.source else {
            return Some(self.render_pane_empty(
                t("fabric_studio.schema.start_title"),
                t("fabric_studio.schema.start_body"),
            ));
        };
        self.render_schema_status(reading, cx)
    }

    /// `None` once `reading` is ready.
    fn render_schema_status(
        &self,
        reading: &Reading,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let name = self.item_name(&reading.key);
        match &reading.status {
            Status::Ready(_) => None,
            Status::Connecting => Some(self.render_pane_empty(
                tf("fabric_studio.schema.reading_title", &[("item", &name)]),
                t("fabric_studio.schema.connecting_body"),
            )),
            Status::Reading => Some(self.render_pane_empty(
                tf("fabric_studio.schema.reading_title", &[("item", &name)]),
                self.schema_progress(),
            )),
            Status::Failed(error) => {
                let title = t(match read_problem(error) {
                    ReadProblem::Denied => "fabric_studio.schema.failed_denied",
                    ReadProblem::Throttled => "fabric_studio.schema.failed_throttled",
                    ReadProblem::Other => "fabric_studio.schema.failed_other",
                });
                Some(
                    div()
                        .flex()
                        .flex_col()
                        .child(self.render_pane_empty(title, error.clone()))
                        .child(
                            div().px(s(16.0)).flex().child(
                                Button::new("fabric-schema-retry")
                                    .small()
                                    .outline()
                                    .label(t("fabric_studio.errors.retry"))
                                    .on_click(cx.listener(|this, _, _, cx| this.reload_schema(cx))),
                            ),
                        )
                        .into_any_element(),
                )
            }
        }
    }

    fn schema_progress(&self) -> String {
        let panel = &self.panels.schema;
        let total = panel.steps.max(panel.queue.len() + 1);
        tf(
            "fabric_studio.schema.progress",
            &[
                ("done", (total - panel.queue.len()).to_string()),
                ("total", total.to_string()),
            ],
        )
    }

    /// The view's output, worked out again only when something changed.
    fn schema_output(&mut self) -> Rc<Output> {
        let sig = (
            self.panels.schema.rev,
            crate::localization::chrome_revision(),
        );
        if let Some((held, output)) = &self.panels.schema.output
            && *held == sig
        {
            return output.clone();
        }
        let output = Rc::new(self.build_schema_output());
        self.panels.schema.output = Some((sig, output.clone()));
        output
    }

    fn build_schema_output(&self) -> Output {
        let panel = &self.panels.schema;
        if panel.view == View::Migrate {
            return view::migrate_view(panel.migration.as_ref(), panel.origin);
        }
        let Some(source) = panel.source.as_ref().filter(|r| r.ready()) else {
            return Output::default();
        };
        let name = self.item_name(&source.key);
        let catalog = &source.catalog;
        match panel.view {
            View::Script => view::script_view(catalog, &panel.rows),
            View::Compare => match panel.target.as_ref().filter(|r| r.ready()) {
                Some(target) => view::compare_view(catalog, &target.catalog, panel.drops),
                None => Output::default(),
            },
            View::Depends => view::depends_view(catalog),
            View::Diagram => view::diagram_view(catalog),
            View::Notes => view::notes_view(
                &source.key,
                &name,
                &panel.notes,
                catalog,
                self.schema_notes_kept(),
            ),
            View::Checks => view::checks_view(catalog, &panel.checks, &panel.outcomes),
            View::Load => {
                view::load_view(catalog, panel.object.as_ref(), &panel.address, panel.file)
            }
            View::Project => {
                let server = source.conn.as_ref().map(|c| c.spec.host.as_str());
                view::project_view(&name, server, catalog)
            }
            View::Migrate => Output::default(),
        }
    }

    fn render_schema_view(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let output = self.schema_output();
        let sig = (
            self.panels.schema.rev,
            crate::localization::chrome_revision(),
        );
        let grid = self.panels.schema.grid.get_or_build(sig, || {
            if output.rows.is_empty() {
                return None;
            }
            let set = crate::tool_dialog::ToolQuerySet {
                columns: output
                    .headers
                    .iter()
                    .map(|name| ResultColumn {
                        name: name.clone(),
                        data_type: "varchar".into(),
                        nullable: true,
                    })
                    .collect(),
                rows: output
                    .rows
                    .iter()
                    .map(|row| {
                        row.iter()
                            .map(|cell| sqlly_core::CellValue::String(cell.clone()))
                            .collect()
                    })
                    .collect(),
            };
            crate::tool_dialog::build_result_grid(&set, cx)
        });
        let height = (output.rows.len().min(GRID_ROWS) + 1) as f32 * Theme::row_height() * 1.35
            + Theme::scaled(12.0);
        let panel = &self.panels.schema;
        let mut lines: Vec<Line> = Vec::new();
        if let Some((warn, text)) = &panel.message {
            lines.push(Line {
                warn: *warn,
                text: text.clone(),
            });
        }
        if panel.view == View::Notes
            && let Some(error) = &panel.notes_error
        {
            lines.push(Line {
                warn: true,
                text: tf("fabric_studio.schema.notes_unreadable", &[("error", error)]),
            });
        }
        if panel.view.reads_item()
            && let Some(reading) = &panel.source
        {
            if let Status::Ready(at) = &reading.status {
                lines.push(Line {
                    warn: false,
                    text: tf("fabric_studio.schema.read_at", &[("time", utc(*at))]),
                });
            }
            let endpoint = self
                .state
                .item(&reading.key)
                .is_some_and(|i| i.item_type != ItemType::Warehouse);
            if endpoint {
                lines.push(Line {
                    warn: false,
                    text: t("fabric_studio.schema.endpoint_note"),
                });
            }
        }
        if panel.busy() {
            lines.push(Line {
                warn: false,
                text: self.schema_progress(),
            });
        }
        let waiting = (panel.view == View::Compare)
            .then(|| match &panel.target {
                None => Some(self.render_pane_empty(
                    t("fabric_studio.schema.target_title"),
                    t("fabric_studio.schema.target_body"),
                )),
                Some(target) => self.render_schema_status(target, cx),
            })
            .flatten();
        let ready = waiting.is_none();
        div()
            .flex()
            .flex_col()
            .gap(s(8.0))
            .pb(s(16.0))
            .child(self.render_schema_controls(&output, cx))
            .children(
                lines
                    .into_iter()
                    .chain(if ready {
                        output.lines.clone()
                    } else {
                        Vec::new()
                    })
                    .map(schema_line),
            )
            .children(waiting)
            .when_some(grid.filter(|_| ready), |d, grid| {
                d.child(
                    div()
                        .mx(s(16.0))
                        .h(px(height))
                        .border_1()
                        .border_color(Theme::border())
                        .rounded(s(4.0))
                        .overflow_hidden()
                        .child(grid),
                )
            })
            .when(ready && !output.script.is_empty(), |d| {
                d.child(schema_preview(&output.script))
            })
            .into_any_element()
    }

    fn render_schema_controls(&self, output: &Rc<Output>, cx: &mut Context<Self>) -> Div {
        let panel = &self.panels.schema;
        let view = panel.view;
        let busy = panel.busy();
        let this = cx.entity();
        let mut row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(s(8.0))
            .px(s(16.0));
        match view {
            View::Script => {
                row = row.child(
                    Button::new("fabric-schema-rows")
                        .small()
                        .outline()
                        .disabled(busy)
                        .label(t("fabric_studio.schema.add_rows"))
                        .tooltip(tf(
                            "fabric_studio.schema.add_rows_tooltip",
                            &[("count", DATA_ROWS)],
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.read_schema_rows(cx))),
                );
            }
            View::Compare => {
                row = row
                    .child(
                        div().w(s(300.0)).child(
                            Select::new(&panel.target_select)
                                .small()
                                .placeholder(t("fabric_studio.schema.pick_target")),
                        ),
                    )
                    .child(
                        Checkbox::new("fabric-schema-drops")
                            .checked(panel.drops)
                            .label(t("fabric_studio.schema.include_drops"))
                            .tooltip(t("fabric_studio.schema.include_drops_tooltip"))
                            .on_click(move |checked: &bool, _w, app| {
                                this.update(app, |this, cx| {
                                    this.panels.schema.drops = *checked;
                                    this.panels.schema.rev += 1;
                                    cx.notify();
                                })
                            }),
                    );
            }
            View::Notes | View::Load => {
                row = row.child(
                    div().w(s(300.0)).child(
                        Select::new(&panel.object_select)
                            .small()
                            .placeholder(t("fabric_studio.schema.pick_object")),
                    ),
                );
            }
            View::Checks => {
                row = row.child(
                    Button::new("fabric-schema-run-checks")
                        .small()
                        .outline()
                        .disabled(busy || panel.checks.checks.is_empty())
                        .label(t("fabric_studio.schema.run_checks"))
                        .tooltip(t("fabric_studio.schema.run_checks_tooltip"))
                        .on_click(cx.listener(|this, _, _, cx| this.run_schema_checks(cx))),
                );
            }
            View::Project => {
                row = row.when(!cfg!(target_arch = "wasm32"), |d| {
                    d.child(
                        Button::new("fabric-schema-save-project")
                            .small()
                            .outline()
                            .label(t("fabric_studio.schema.save_project"))
                            .on_click(cx.listener(|this, _, _, cx| this.save_schema_project(cx))),
                    )
                });
            }
            View::Migrate => {
                row = row
                    .child(segmented_control(
                        "fabric-schema-origin",
                        Origin::ALL.map(|o| (o, origin_word(o))),
                        panel.origin,
                        move |origin, _w, app| {
                            this.update(app, |this, cx| {
                                this.panels.schema.origin = origin;
                                this.panels.schema.rev += 1;
                                cx.notify();
                            })
                        },
                    ))
                    .when(!cfg!(target_arch = "wasm32"), |d| {
                        d.child(
                            Button::new("fabric-schema-open-file")
                                .small()
                                .outline()
                                .disabled(panel.analyzing)
                                .label(t("fabric_studio.schema.open_file"))
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.open_migration_file(cx)),
                                ),
                        )
                    })
                    .child(
                        Button::new("fabric-schema-migrate-sample")
                            .small()
                            .ghost()
                            .disabled(panel.analyzing)
                            .label(t("fabric_studio.schema.migrate_sample"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.analyze_sample_script(window, cx)
                            })),
                    )
                    .child(primary_button(
                        Button::new("fabric-schema-analyze")
                            .small()
                            .label(t("fabric_studio.schema.analyze"))
                            .on_click(cx.listener(|this, _, _, cx| this.analyze_pasted_script(cx))),
                        panel.analyzing,
                    ));
            }
            View::Depends | View::Diagram => {}
        }
        if busy && matches!(panel.current, Some((_, Step::Rows(_) | Step::Check(_)))) {
            row = row.child(
                Button::new("fabric-schema-stop")
                    .small()
                    .outline()
                    .label(t("fabric_studio.schema.stop"))
                    .tooltip(t("fabric_studio.schema.stop_tooltip"))
                    .on_click(cx.listener(|this, _, _, cx| this.stop_schema_queue(cx))),
            );
        }
        if view == View::Load {
            row = row
                .child(
                    div()
                        .flex_1()
                        .min_w(s(280.0))
                        .child(Input::new(&panel.address_input).small()),
                )
                .child(self.schema_file_type(cx))
                .when(!cfg!(target_arch = "wasm32"), |d| {
                    // Only a warehouse keeps its tables under its own ID in
                    // OneLake, and sample tables are in no OneLake at all.
                    let warehouse = panel.source.as_ref().is_some_and(|r| {
                        r.conn.is_some()
                            && self
                                .state
                                .item(&r.key)
                                .is_some_and(|i| i.item_type == ItemType::Warehouse)
                    });
                    d.child(
                        Button::new("fabric-schema-export")
                            .small()
                            .outline()
                            .disabled(!warehouse || panel.object.is_none())
                            .label(t("fabric_studio.schema.export_table"))
                            .tooltip(t("fabric_studio.schema.export_tooltip"))
                            .on_click(cx.listener(|this, _, _, cx| this.export_schema_table(cx))),
                    )
                });
        }
        let blocked = view == View::Compare && !panel.target.as_ref().is_some_and(Reading::ready);
        if !output.script.is_empty() && !blocked {
            row = row.child(div().flex_1());
            if output.sql {
                let side = if view == View::Compare {
                    Side::Target
                } else {
                    Side::Source
                };
                let sql = output.clone();
                let open = Button::new("fabric-schema-open-sql")
                    .small()
                    .label(t("fabric_studio.schema.open_script"))
                    .tooltip(t("fabric_studio.schema.open_script_tooltip"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_schema_sql(sql.script.clone(), side, cx)
                    }));
                // The migration view's one accent button is Check script.
                row = row.child(if view == View::Migrate {
                    open.outline()
                } else {
                    open.primary()
                });
            }
            let text = output.clone();
            row = row.child(
                Button::new("fabric-schema-copy")
                    .small()
                    .outline()
                    .label(t("fabric_studio.schema.copy_script"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.copy(text.script.clone(), "fabric_studio.notices.copied", cx)
                    })),
            );
        }
        if view == View::Migrate
            && let Some(m) = &panel.migration
            && !m.source.tables.is_empty()
        {
            row = row
                .child(
                    Button::new("fabric-schema-copy-steps")
                        .small()
                        .outline()
                        .label(t("fabric_studio.schema.copy_data_steps"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            let panel = &this.panels.schema;
                            if let Some(m) = &panel.migration {
                                let text = copy_script(m, panel.origin);
                                this.copy(text, "fabric_studio.notices.copied", cx);
                            }
                        })),
                )
                .child(
                    Button::new("fabric-schema-copy-report")
                        .small()
                        .outline()
                        .label(t("fabric_studio.schema.copy_report"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(m) = &this.panels.schema.migration {
                                let text = m.report();
                                this.copy(text, "fabric_studio.notices.copied", cx);
                            }
                        })),
                );
        }
        let mut out = div().flex().flex_col().gap(s(8.0)).child(row);
        if view == View::Migrate {
            out = out.child(
                div()
                    .px(s(16.0))
                    .font_family(mono())
                    .child(Textarea::new(&panel.script_input)),
            );
        }
        if view == View::Notes && panel.object.is_some() {
            out = out
                .child(div().px(s(16.0)).child(Textarea::new(&panel.note_input)))
                .child(
                    div().px(s(16.0)).child(
                        div().flex().child(
                            Button::new("fabric-schema-save-note")
                                .small()
                                .outline()
                                .label(t("fabric_studio.schema.save_note"))
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.commit_schema_note(cx)),
                                ),
                        ),
                    ),
                );
        }
        out
    }

    fn schema_file_type(&self, cx: &mut Context<Self>) -> AnyElement {
        let this = cx.entity();
        segmented_control(
            "fabric-schema-file-type",
            [
                (FileType::Parquet, "Parquet"),
                (FileType::Csv, "CSV"),
                (FileType::JsonLines, "JSONL"),
            ],
            self.panels.schema.file,
            move |file, _w, app| {
                this.update(app, |this, cx| {
                    this.panels.schema.file = file;
                    this.panels.schema.rev += 1;
                    cx.notify();
                })
            },
        )
        .into_any_element()
    }
}

fn schema_line(line: Line) -> Div {
    let glyph = if line.warn {
        glyph(IconName::TriangleAlert, Theme::warning())
    } else {
        icon(AppIcon::Info, Theme::text_dim())
    };
    div()
        .flex()
        .flex_row()
        .items_start()
        .gap(s(6.0))
        .px(s(16.0))
        .child(div().flex_none().pt(s(2.0)).child(glyph))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .whitespace_normal()
                .text_color(if line.warn {
                    Theme::text()
                } else {
                    Theme::text_dim()
                })
                .child(line.text),
        )
}

/// The first lines of a script, and how many there are.
fn schema_preview(script: &str) -> Div {
    let total = script.lines().count();
    let shown: String = script
        .lines()
        .take(PREVIEW_LINES)
        .map(|line| {
            let mut cut: String = line.chars().take(400).collect();
            cut.push('\n');
            cut
        })
        .collect();
    div()
        .mx(s(16.0))
        .flex()
        .flex_col()
        .gap(s(4.0))
        .child(
            div()
                .id("fabric-schema-script")
                .max_h(s(360.0))
                .overflow_scroll()
                .border_1()
                .border_color(Theme::border())
                .rounded(s(4.0))
                .p(s(8.0))
                .font_family(mono())
                .text_color(Theme::text())
                .whitespace_nowrap()
                .child(shown),
        )
        .when(total > PREVIEW_LINES, |d| {
            d.child(div().text_color(Theme::text_dim()).child(tf(
                "fabric_studio.schema.preview_cut",
                &[("shown", PREVIEW_LINES), ("total", total)],
            )))
        })
}
