//! The Schema drift section: the table tabs, the column comparison and the
//! findings with their next steps.

use super::*;

/// What the Schema drift page lists, top to bottom: the findings and the
/// column header, one entry per column row, then evidence and next steps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DriftEntry {
    Head,
    Row(usize),
    Tail,
}

fn drift_entries(rows: usize) -> Vec<DriftEntry> {
    let mut entries = Vec::with_capacity(rows + 2);
    entries.push(DriftEntry::Head);
    entries.extend((0..rows).map(DriftEntry::Row));
    entries.push(DriftEntry::Tail);
    entries
}

pub(super) fn split_table_name(qualified: &str) -> (String, String) {
    match qualified.split_once('.') {
        Some((schema, table)) => (schema.to_string(), table.to_string()),
        None => ("dbo".to_string(), qualified.to_string()),
    }
}

fn verdict_key(v: ColumnVerdict) -> &'static str {
    match v {
        ColumnVerdict::Match => "fabric_studio.drift.verdict_match",
        ColumnVerdict::MissingInSql => "fabric_studio.drift.verdict_missing_in_sql",
        ColumnVerdict::MissingInDelta => "fabric_studio.drift.verdict_missing_in_delta",
        ColumnVerdict::TypeDiffers => "fabric_studio.drift.verdict_type_differs",
        ColumnVerdict::CasingDiffers => "fabric_studio.drift.verdict_casing_differs",
        ColumnVerdict::UnsupportedType => "fabric_studio.drift.verdict_unsupported_type",
        ColumnVerdict::EndpointNotRead => "fabric_studio.drift.verdict_not_compared",
    }
}

/// Label size of a drift table segment, as a share of the interface font
/// (what [`crate::segmented::segment_shell`] uses).
const DRIFT_TAB_FONT: f32 = 0.9;

/// Tooltip of a drift table segment: where the table lives and how many
/// differences it has.
fn drift_tab_tooltip(lakehouse: &str, table: &str, count: usize) -> String {
    match count {
        0 => tf(
            "fabric_studio.drift.tab_tooltip_clean",
            &[("lakehouse", lakehouse), ("table", table)],
        ),
        1 => tf(
            "fabric_studio.drift.tab_tooltip_one",
            &[("lakehouse", lakehouse), ("table", table)],
        ),
        n => tf(
            "fabric_studio.drift.tab_tooltip_many",
            &[
                ("lakehouse", lakehouse),
                ("table", table),
                ("count", n.to_string().as_str()),
            ],
        ),
    }
}

/// Muted detail of a drift table in the select: its lakehouse and how many
/// differences it has.
pub(super) fn drift_picker_detail(lakehouse: &str, count: usize) -> String {
    match count {
        0 => tf(
            "fabric_studio.drift.picker_detail_clean",
            &[("lakehouse", lakehouse)],
        ),
        1 => tf(
            "fabric_studio.drift.picker_detail_one",
            &[("lakehouse", lakehouse)],
        ),
        n => tf(
            "fabric_studio.drift.picker_detail_many",
            &[("lakehouse", lakehouse), ("count", n.to_string().as_str())],
        ),
    }
}

/// A next step as a sentence, its column names marked as [`code`].
/// `live` is false on the sample tenant, which has no Refresh endpoint metadata button to name.
fn next_step_text(step: &NextStep, live: bool) -> String {
    let columns = |cols: &[String]| {
        cols.iter()
            .map(|c| code(c))
            .collect::<Vec<_>>()
            .join(&t("fabric_studio.drift.list_separator"))
    };
    match step {
        NextStep::WaitForSync => t("fabric_studio.drift.next_sync"),
        NextStep::CheckPermissions { columns: cols } if cols.is_empty() => {
            t("fabric_studio.drift.next_permissions_table")
        }
        NextStep::CheckPermissions { columns: cols } => tf(
            "fabric_studio.drift.next_permissions",
            &[("columns", columns(cols).as_str())],
        ),
        NextStep::CheckTypes { columns: cols } => tf(
            "fabric_studio.drift.next_types",
            &[("columns", columns(cols).as_str())],
        ),
        NextStep::CheckCasing { columns: cols } => tf(
            "fabric_studio.drift.next_casing",
            &[("columns", columns(cols).as_str())],
        ),
        NextStep::RefreshEndpoint if live => t("fabric_studio.drift.next_portal"),
        NextStep::RefreshEndpoint => t("fabric_studio.drift.next_portal_sample"),
    }
}

/// The glyph beside a column result: a warning for a real mismatch, a muted
/// info mark for a type the endpoint does not expose (expected), none for a
/// match.
fn verdict_mark(v: ColumnVerdict) -> Option<Icon> {
    match v {
        ColumnVerdict::Match | ColumnVerdict::EndpointNotRead => None,
        ColumnVerdict::UnsupportedType => Some(icon(AppIcon::Info, Theme::text_dim())),
        _ => Some(glyph(IconName::TriangleAlert, Theme::warning())),
    }
}

/// A finding's glyph and sentence (identifiers and types marked as
/// [`code`]). Mismatches warn, a clean table gets a check, expected and
/// candidate notes stay muted.
fn finding_line(f: &Finding) -> (Icon, String) {
    let warn = || glyph(IconName::TriangleAlert, Theme::warning());
    match f {
        Finding::TableMissingInSql => (
            warn(),
            t("fabric_studio.drift.finding_table_missing_in_sql"),
        ),
        Finding::TableMissingInDelta => (
            warn(),
            t("fabric_studio.drift.finding_table_missing_in_delta"),
        ),
        Finding::ColumnMissingInSql { column } => (
            warn(),
            tf(
                "fabric_studio.drift.finding_column_missing_in_sql",
                &[("column", code(column).as_str())],
            ),
        ),
        Finding::ColumnMissingInDelta { column } => (
            warn(),
            tf(
                "fabric_studio.drift.finding_column_missing_in_delta",
                &[("column", code(column).as_str())],
            ),
        ),
        Finding::TypeDiffers {
            column,
            delta_type,
            sql_type,
            expected_sql_type,
        } => (
            warn(),
            // "which should appear as X" says nothing when X is the Delta
            // type itself (decimal(18,2) stays decimal(18,2)).
            if expected_sql_type.eq_ignore_ascii_case(delta_type) {
                tf(
                    "fabric_studio.drift.finding_type_differs_direct",
                    &[
                        ("column", code(column).as_str()),
                        ("delta_type", code(delta_type).as_str()),
                        ("sql_type", code(sql_type).as_str()),
                    ],
                )
            } else {
                tf(
                    "fabric_studio.drift.finding_type_differs",
                    &[
                        ("column", code(column).as_str()),
                        ("delta_type", code(delta_type).as_str()),
                        ("sql_type", code(sql_type).as_str()),
                        ("expected_type", code(expected_sql_type).as_str()),
                    ],
                )
            },
        ),
        Finding::CasingDiffers {
            delta_name,
            sql_name,
        } => (
            warn(),
            tf(
                "fabric_studio.drift.finding_casing_differs",
                &[
                    ("delta_name", code(delta_name).as_str()),
                    ("sql_name", code(sql_name).as_str()),
                ],
            ),
        ),
        Finding::UnsupportedType { column, delta_type } => (
            icon(AppIcon::Info, Theme::text_dim()),
            tf(
                "fabric_studio.drift.finding_unsupported_type",
                &[
                    ("column", code(column).as_str()),
                    ("delta_type", code(delta_type).as_str()),
                ],
            ),
        ),
        Finding::PossibleSyncDelay {
            delta_committed_at,
            sql_observed_at,
            table_changed,
        } => (
            icon(AppIcon::History, Theme::text_dim()),
            tf(
                if *table_changed {
                    "fabric_studio.drift.finding_possible_sync_delay_table"
                } else {
                    "fabric_studio.drift.finding_possible_sync_delay"
                },
                &[
                    ("delta_time", code(&utc(*delta_committed_at)).as_str()),
                    ("sql_time", code(&utc(*sql_observed_at)).as_str()),
                ],
            ),
        ),
        Finding::NoDifferences => (
            glyph(IconName::CircleCheck, Theme::success()),
            t("fabric_studio.drift.finding_no_differences"),
        ),
        Finding::EndpointNotRead => (
            icon(AppIcon::Info, Theme::text_dim()),
            t("fabric_studio.drift.finding_endpoint_not_read"),
        ),
    }
}

impl FabricStudioView {
    fn open_drift_sql(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.current_drift_target() else {
            return;
        };
        let (schema, table) = split_table_name(&target.report.table);
        let lakehouse = target.lakehouse.clone();
        let sql = sqlly_fabric::drift::sql_columns_query(&schema, &table);
        self.open_drift_sql_for(lakehouse, sql, cx);
    }

    fn current_drift_target(&self) -> Option<&DriftTarget> {
        self.state.drift.ready()?.get(self.state.selected_table)
    }

    pub(super) fn render_drift(&self, cx: &mut Context<Self>) -> AnyElement {
        let targets = match &self.state.drift {
            Load::NotLoaded if matches!(self.state.mode, Mode::Live { .. }) => {
                return self.render_drift_live_start(cx);
            }
            Load::NotLoaded => return self.render_not_loaded(cx),
            Load::Loading => {
                return self.render_center_state(
                    AppIcon::Loading,
                    t("fabric_studio.drift.loading_title"),
                    String::new(),
                    None,
                );
            }
            Load::Failed(f) => return self.render_failure(f, RetryTarget::Nothing, cx),
            Load::Ready(t) => t,
        };
        let Some(target) = targets.get(self.state.selected_table) else {
            return self.render_center_state(
                AppIcon::DiffResults,
                t("fabric_studio.drift.no_tables_title"),
                t("fabric_studio.drift.no_tables_body"),
                None,
            );
        };
        let report = &target.report;
        let selected = self.state.selected_table;

        // Segments name the table only (the lakehouse joins it when two
        // lakehouses share a table name); the tooltip carries both.
        let labels: Vec<String> = targets
            .iter()
            .map(|tg| {
                let shared = targets
                    .iter()
                    .filter(|o| o.report.table == tg.report.table)
                    .count()
                    > 1;
                if shared {
                    format!("{} · {}", self.item_name(&tg.lakehouse), tg.report.table)
                } else {
                    tg.report.table.clone()
                }
            })
            .collect();
        let (pane_width, measured_advance) = self.drift_metrics.get();
        let advance = if measured_advance > 0.0 {
            measured_advance
        } else {
            Theme::font_size_ratio(DRIFT_TAB_FONT) * 0.6
        };
        let sc = Theme::scaled;
        let segmented_width: f32 = labels
            .iter()
            .zip(targets.iter())
            .map(|(label, tg)| {
                let count = tg.report.difference_count();
                let badge_chars = if count > 0 {
                    count.to_string().len()
                } else {
                    0
                };
                // Label, badge glyph and digits, gaps, side padding, border.
                (label.chars().count() + badge_chars) as f32 * advance * 1.1
                    + Theme::inline_icon_size()
                    + sc(6.0 + 20.0)
                    + 2.0
            })
            .sum::<f32>()
            + sc(2.0) * targets.len().saturating_sub(1) as f32
            + sc(4.0)
            + 2.0;
        let sql_label = t("fabric_studio.drift.open_sql_check");
        let layout = state::drift_header_layout(
            targets.len(),
            state::DriftHeaderWidths {
                available: if pane_width > 0.0 {
                    pane_width - sc(32.0)
                } else {
                    0.0
                },
                title: t(Section::Drift.label_key()).chars().count() as f32 * advance * 1.2
                    + sc(8.0),
                segmented: segmented_width,
                select: sc(320.0),
                sql_button: sql_label.chars().count() as f32 * advance * 1.1 + sc(24.0),
                gap: sc(8.0),
            },
        );

        let mut picker = self.section_header(Section::Drift, cx);
        if layout.segmented {
            let view = cx.entity().downgrade();
            let select_table = Rc::new(move |ix: usize, _w: &mut Window, cx: &mut App| {
                let _ = view.update(cx, |this, cx| {
                    this.state.selected_table = ix;
                    cx.notify();
                });
            });
            let track = segmented_track()
                .id("fabric-drift-table")
                .h(rems(CONTROL_REMS))
                .p(s(2.0))
                .children(
                    targets
                        .iter()
                        .zip(labels)
                        .enumerate()
                        .map(|(ix, (tg, label))| {
                            let count = tg.report.difference_count();
                            let tip = drift_tab_tooltip(
                                &self.item_name(&tg.lakehouse),
                                &tg.report.table,
                                count,
                            );
                            let on_pick = select_table.clone();
                            segment_shell(("fabric-drift-tab", ix), ix == selected)
                                .h_full()
                                .gap(s(6.0))
                                .text_size(px(Theme::font_size_ratio(DRIFT_TAB_FONT)))
                                .child(label)
                                .child(if count > 0 {
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(s(3.0))
                                        .child(glyph(IconName::TriangleAlert, Theme::warning()))
                                        .child(
                                            div()
                                                .font_family(mono())
                                                .text_color(Theme::text_dim())
                                                .child(count.to_string()),
                                        )
                                } else {
                                    div().child(glyph(IconName::CircleCheck, Theme::success()))
                                })
                                .tooltip(move |window, cx| {
                                    Tooltip::new(tip.clone()).build(window, cx)
                                })
                                .on_mouse_down(gpui::MouseButton::Left, move |_ev, window, cx| {
                                    on_pick(ix, window, cx);
                                })
                        }),
                );
            picker = picker.child(segmented_keys(
                track,
                &self.drift_tabs_focus,
                targets.len(),
                selected,
                move |ix, window, cx| select_table(ix, window, cx),
            ));
        } else {
            picker = picker.child(
                div()
                    .w(s(320.0))
                    .child(Select::new(&self.drift_picker).small().menu_width(s(420.0))),
            );
        }
        let sql_off = self.drift_sql_disabled_reason();
        let sql_button = Button::new("fabric-drift-sql")
            .small()
            .outline()
            .disabled(sql_off.is_some())
            .on_click(cx.listener(|this, _, _, cx| this.open_drift_sql(cx)));
        picker = picker
            .child(div().flex_1())
            .child(
                Button::new("fabric-drift-copy-csv")
                    .small()
                    .outline()
                    .label(t("fabric_studio.drift.copy_csv"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(tg) = this.current_drift_target() {
                            let csv = sqlly_fabric::surface_export::drift_to_csv(&tg.report);
                            this.copy(csv, "fabric_studio.notices.copied", cx);
                        }
                    })),
            )
            .child(
                Button::new("fabric-drift-copy-md")
                    .small()
                    .outline()
                    .label(t("fabric_studio.drift.copy_md"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(tg) = this.current_drift_target() {
                            let md = sqlly_fabric::surface_export::drift_to_markdown(&tg.report);
                            this.copy(md, "fabric_studio.notices.copied", cx);
                        }
                    })),
            )
            .child(
                Button::new("fabric-drift-copy-json")
                    .small()
                    .outline()
                    .label(t("fabric_studio.drift.copy_json"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(tg) = this.current_drift_target() {
                            let json = sqlly_fabric::surface_export::drift_to_json(&tg.report);
                            this.copy(json, "fabric_studio.notices.copied", cx);
                        }
                    })),
            )
            .when_some(sql_off, |d, why| {
                d.child(
                    div()
                        .min_w_0()
                        .flex_shrink_1()
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .text_color(Theme::text_dim())
                        .child(why),
                )
            })
            .child(if layout.compact_sql_button {
                sql_button
                    .icon(Icon::empty().path(AppIcon::Terminal.path()))
                    .tooltip(t("fabric_studio.drift.open_sql_check_icon_tooltip"))
            } else {
                sql_button
                    .label(sql_label)
                    .tooltip(t("fabric_studio.drift.open_sql_check_tooltip"))
            });

        let entries = self.drift_list.sync(
            (self.generation, self.state.drift_rev, selected),
            drift_entries(report.rows.len()),
        );
        let metrics = self.drift_metrics.clone();
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            // Records the pane width and segment font advance; paints nothing.
            .child(
                canvas(
                    move |bounds, window, _cx| {
                        let width = f32::from(bounds.size.width);
                        let advance =
                            Theme::char_advance(window, Theme::font_size_ratio(DRIFT_TAB_FONT));
                        let (w, a) = metrics.get();
                        if (w - width).abs() > 0.5 || (a - advance).abs() > 0.01 {
                            metrics.set((width, advance));
                            window.refresh();
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            )
            .child(picker)
            // The page under the picker is one virtual list: a table with
            // thousands of columns builds only the rows in view.
            .child(
                div().id("fabric-drift-body").flex_1().min_h_0().child(
                    gpui::list(
                        self.drift_list.state(),
                        cx.processor(move |this, ix: usize, _window, cx| match entries.get(ix) {
                            Some(entry) => this.render_drift_entry(*entry, cx),
                            None => div().into_any_element(),
                        }),
                    )
                    .size_full(),
                ),
            )
            .into_any_element()
    }

    /// One entry of the Schema drift page, inside the page's side padding
    /// and width limit.
    fn render_drift_entry(&self, entry: DriftEntry, cx: &mut Context<Self>) -> AnyElement {
        let Some(target) = self
            .state
            .drift
            .ready()
            .and_then(|targets| targets.get(self.state.selected_table))
        else {
            return div().into_any_element();
        };
        let block = match entry {
            DriftEntry::Head => self.render_drift_head(target, cx),
            DriftEntry::Row(ix) => match target.report.rows.get(ix) {
                Some(row) => Self::render_drift_row(ix, row).into_any_element(),
                None => div().into_any_element(),
            },
            DriftEntry::Tail => self.render_drift_tail(target, cx),
        };
        div()
            .px(s(16.0))
            .max_w(s(SECTION_MAX_WIDTH))
            .child(block)
            .into_any_element()
    }

    /// The top of the page: the endpoint line, the findings and the header
    /// of the side-by-side columns.
    fn render_drift_head(&self, target: &DriftTarget, cx: &mut Context<Self>) -> AnyElement {
        let report = &target.report;
        // Findings in plain sentences, identifiers and types in the code font.
        let mut findings = div().flex().flex_col().gap(s(6.0));
        for f in &report.findings {
            let (mark, line) = finding_line(f);
            findings = findings.child(
                div()
                    .flex()
                    .flex_row()
                    .items_start()
                    .gap(s(8.0))
                    .child(div().flex_none().pt(s(3.0)).child(mark))
                    .child(div().flex_1().min_w_0().child(code_text(line))),
            );
        }

        // Side-by-side columns. Times live in Evidence, so each header is a
        // single line that never wraps mid-value.
        let delta_head = match report.delta_version {
            Some(v) => tf(
                "fabric_studio.drift.delta_title",
                &[("version", &v.to_string())],
            ),
            None => t("fabric_studio.drift.delta_header_missing"),
        };
        let sql_head = if report.endpoint_not_read() {
            t("fabric_studio.drift.sql_header_not_read")
        } else if report.sql_observed_at.is_some() {
            t("fabric_studio.drift.sql_title")
        } else {
            t("fabric_studio.drift.sql_header_missing")
        };
        let head_cell = |title: String| {
            div()
                .flex_1()
                .min_w_0()
                .text_color(Theme::text_dim())
                .overflow_hidden()
                .text_ellipsis()
                .whitespace_nowrap()
                .child(title)
        };
        let grid_head = div().flex().flex_col().child(
            div()
                .flex()
                .flex_row()
                .gap(s(12.0))
                .min_h(px(Theme::row_height()))
                .py(s(4.0))
                .items_end()
                .border_b_1()
                .border_color(Theme::border())
                .child(head_cell(delta_head))
                .child(head_cell(sql_head))
                .child(head_cell(t("fabric_studio.drift.verdict_header"))),
        );
        let endpoint_bar = self.drift_endpoint_bar(target, cx);
        div()
            .flex()
            .flex_col()
            .gap(s(20.0))
            .pt(s(16.0))
            .children(endpoint_bar)
            .child(findings)
            .child(grid_head)
            .into_any_element()
    }

    /// One row of the side-by-side columns.
    fn render_drift_row(row_ix: usize, row: &sqlly_fabric::drift::ColumnRow) -> Div {
        // Name and type each ellipsize; the tooltip has the full pair.
        let cell = |side: usize, name: Option<(&str, &str)>| match name {
            Some((n, ty)) => {
                let full = format!("{n} {ty}");
                div()
                    .id(("fabric-drift-cell", row_ix * 2 + side))
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .gap(s(8.0))
                    .font_family(mono())
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .text_color(Theme::text())
                            .child(n.to_string()),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .text_color(Theme::text_dim())
                            .child(ty.to_string()),
                    )
                    .tooltip(move |window, cx| Tooltip::new(full.clone()).build(window, cx))
            }
            None => div()
                .id(("fabric-drift-cell", row_ix * 2 + side))
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .text_ellipsis()
                .whitespace_nowrap()
                .text_color(Theme::text_dim())
                .child(t("fabric_studio.drift.not_visible")),
        };
        let quiet = matches!(
            row.verdict,
            ColumnVerdict::Match | ColumnVerdict::UnsupportedType
        );
        div()
            .flex()
            .flex_row()
            .gap(s(12.0))
            .h(px(Theme::row_height()))
            .items_center()
            .border_b_1()
            .border_color(Theme::border())
            .child(cell(
                0,
                row.delta
                    .as_ref()
                    .map(|c| (c.name.as_str(), c.data_type.as_str())),
            ))
            .child(cell(
                1,
                row.sql
                    .as_ref()
                    .map(|c| (c.name.as_str(), c.data_type.as_str())),
            ))
            .child(
                // Same share as the two schema columns so long
                // results stay inside the table's rules.
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(s(6.0))
                    .text_color(if quiet {
                        Theme::text_dim()
                    } else {
                        Theme::text()
                    })
                    .when_some(verdict_mark(row.verdict), |d, mark| {
                        d.child(div().flex_none().child(mark))
                    })
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(t(verdict_key(row.verdict))),
                    ),
            )
    }

    /// The bottom of the page: evidence and next steps.
    fn render_drift_tail(&self, target: &DriftTarget, cx: &mut Context<Self>) -> AnyElement {
        let report = &target.report;
        let evidence = div()
            .flex()
            .flex_col()
            .child(
                self.fact_row(
                    t("fabric_studio.drift.evidence_delta_committed"),
                    report
                        .delta_committed_at
                        .map(utc)
                        .unwrap_or_else(|| "-".into()),
                    true,
                    None,
                    cx,
                ),
            )
            .child(self.fact_row(
                t("fabric_studio.drift.evidence_sql"),
                match report.sql_observed_at {
                    Some(at) => utc(at),
                    None if report.endpoint_not_read() => {
                        t("fabric_studio.drift.evidence_sql_not_read")
                    }
                    None => "-".into(),
                },
                true,
                None,
                cx,
            ))
            .child(self.fact_row(
                t("fabric_studio.drift.evidence_identity"),
                report.identity.clone().unwrap_or_else(|| "-".into()),
                false,
                None,
                cx,
            ))
            .child(
                self.fact_row(
                    t("fabric_studio.drift.evidence_rules"),
                    report.rules_version.to_string(),
                    true,
                    None,
                    cx,
                )
                .id("fabric-drift-rules")
                .tooltip(|window, cx| {
                    Tooltip::new(t("fabric_studio.drift.rules_tooltip")).build(window, cx)
                }),
            )
            .child(self.fact_row(
                t("fabric_studio.inspector.source"),
                if self.state.is_sample() {
                    source_label(FactSource::SampleData)
                } else {
                    source_label(FactSource::DeltaLog)
                },
                false,
                None,
                cx,
            ));

        // Next steps come from this table's findings, naming its columns.
        let steps = report.next_steps();
        let live = matches!(self.state.mode, Mode::Live { .. });
        let column = || {
            div()
                .flex_1()
                .flex_basis(s(300.0))
                .min_w_0()
                .flex()
                .flex_col()
                .gap(s(4.0))
        };
        let next_steps = column()
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(t("fabric_studio.drift.next_title")),
            )
            .children(steps.iter().map(|step| {
                div()
                    .flex()
                    .flex_row()
                    .gap(s(8.0))
                    .text_color(Theme::text_dim())
                    .child(div().flex_none().child("·"))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(code_text(next_step_text(step, live))),
                    )
            }));
        div()
            .pt(s(20.0))
            .pb(s(16.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(s(32.0))
                    .child(
                        column()
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(t("fabric_studio.drift.evidence_title")),
                            )
                            .child(evidence),
                    )
                    .when(!steps.is_empty(), |d| d.child(next_steps)),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_drift_page_lists_one_entry_per_column_row() {
        assert_eq!(drift_entries(0), [DriftEntry::Head, DriftEntry::Tail]);
        let entries = drift_entries(3);
        assert_eq!(entries.len(), 5);
        assert_eq!(entries[1], DriftEntry::Row(0));
        assert_eq!(entries[3], DriftEntry::Row(2));
        assert_eq!(entries[4], DriftEntry::Tail);
    }

    #[test]
    fn table_names_split_on_schema() {
        assert_eq!(
            split_table_name("dbo.orders"),
            ("dbo".into(), "orders".into())
        );
        assert_eq!(split_table_name("orders"), ("dbo".into(), "orders".into()));
    }
}
