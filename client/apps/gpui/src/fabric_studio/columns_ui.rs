//! Lineage ▸ Columns drawn: the table and column pickers, what breaks or
//! where the column comes from, and what is missing from the answer.

use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};
use sqlly_fabric::column_lineage::export;
use sqlly_fabric::column_lineage::graph::{Evidence, ProcessKind, UnknownReason, Usage};
use sqlly_fabric::column_lineage::impact::{Effect, Hit, Reached, Step};
#[cfg(not(target_arch = "wasm32"))]
use sqlly_fabric::column_lineage::openlineage;

use super::columns::{Entry, Missing, Reply, Row, SqlRead, entries};
use super::*;

/// Docs page explaining evidence levels and unknowns.
const COLUMN_DOCS_URL: &str = "https://sqlly.app/docs/fabric-studio/column-lineage";

/// Side padding of a row, and how far its path is set in.
const PAD: f32 = 16.0;
const INDENT: f32 = 24.0;

fn evidence_key(e: Evidence) -> (&'static str, &'static str) {
    match e {
        Evidence::Observed => (
            "fabric_studio.columns.evidence_observed",
            "fabric_studio.columns.evidence_observed_tooltip",
        ),
        Evidence::Declared => (
            "fabric_studio.columns.evidence_declared",
            "fabric_studio.columns.evidence_declared_tooltip",
        ),
        Evidence::Parsed => (
            "fabric_studio.columns.evidence_parsed",
            "fabric_studio.columns.evidence_parsed_tooltip",
        ),
        Evidence::NameMatch => (
            "fabric_studio.columns.evidence_name_match",
            "fabric_studio.columns.evidence_name_match_tooltip",
        ),
    }
}

fn kind_key(k: ProcessKind) -> &'static str {
    match k {
        ProcessKind::View => "fabric_studio.columns.kind_view",
        ProcessKind::Procedure => "fabric_studio.columns.kind_procedure",
        ProcessKind::Function => "fabric_studio.columns.kind_function",
        ProcessKind::Notebook => "fabric_studio.columns.kind_notebook",
        ProcessKind::Copy => "fabric_studio.columns.kind_copy",
        ProcessKind::Script => "fabric_studio.columns.kind_script",
        ProcessKind::Pipeline => "fabric_studio.columns.kind_pipeline",
        ProcessKind::Dataflow => "fabric_studio.columns.kind_dataflow",
        ProcessKind::Shortcut => "fabric_studio.columns.kind_shortcut",
        ProcessKind::ModelTable => "fabric_studio.columns.kind_model_table",
        ProcessKind::Measure => "fabric_studio.columns.kind_measure",
        ProcessKind::CalculatedColumn => "fabric_studio.columns.kind_calculated_column",
        ProcessKind::SecurityRule => "fabric_studio.columns.kind_security_rule",
        ProcessKind::Relationship => "fabric_studio.columns.kind_relationship",
        ProcessKind::Visual => "fabric_studio.columns.kind_visual",
        ProcessKind::Run => "fabric_studio.columns.kind_run",
    }
}

fn usage_key(u: Usage) -> &'static str {
    match u {
        Usage::Identity => "fabric_studio.columns.usage_identity",
        Usage::Transformation => "fabric_studio.columns.usage_transformation",
        Usage::Aggregation => "fabric_studio.columns.usage_aggregation",
        Usage::Join => "fabric_studio.columns.usage_join",
        Usage::GroupBy => "fabric_studio.columns.usage_group_by",
        Usage::Filter => "fabric_studio.columns.usage_filter",
        Usage::Sort => "fabric_studio.columns.usage_sort",
        Usage::Window => "fabric_studio.columns.usage_window",
        Usage::Conditional => "fabric_studio.columns.usage_conditional",
    }
}

fn column_gap_key(r: UnknownReason) -> &'static str {
    match r {
        UnknownReason::Dynamic => "fabric_studio.columns.reason_dynamic",
        UnknownReason::NotParsed => "fabric_studio.columns.reason_not_parsed",
        UnknownReason::Ambiguous => "fabric_studio.columns.reason_ambiguous",
        UnknownReason::ColumnNotFound => "fabric_studio.columns.reason_column_not_found",
        UnknownReason::ColumnsNotKnown => "fabric_studio.columns.reason_columns_not_known",
        UnknownReason::NotFollowed => "fabric_studio.columns.reason_not_followed",
        UnknownReason::OutsideSource => "fabric_studio.columns.reason_outside_source",
        UnknownReason::NotReadable => "fabric_studio.columns.reason_not_readable",
        UnknownReason::Limit => "fabric_studio.columns.reason_limit",
        UnknownReason::Mentioned => "fabric_studio.columns.reason_mentioned",
        UnknownReason::TableMentioned => "fabric_studio.columns.reason_table_mentioned",
        UnknownReason::OnlyInComments => "fabric_studio.columns.reason_only_in_comments",
        UnknownReason::UnreadTable => "fabric_studio.columns.reason_unread_table",
    }
}

/// A file the graph can be saved to.
#[derive(Clone, Copy)]
enum GraphFile {
    OpenLineage,
    Json,
    Csv,
    Markdown,
    Mermaid,
}

impl GraphFile {
    const ALL: [GraphFile; 5] = [
        GraphFile::OpenLineage,
        GraphFile::Json,
        GraphFile::Csv,
        GraphFile::Markdown,
        GraphFile::Mermaid,
    ];

    /// Format names are not translated.
    fn name(self) -> &'static str {
        match self {
            GraphFile::OpenLineage => "OpenLineage",
            GraphFile::Json => "JSON",
            GraphFile::Csv => "CSV",
            GraphFile::Markdown => "Markdown",
            GraphFile::Mermaid => "Mermaid",
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn file_name(self) -> &'static str {
        match self {
            GraphFile::OpenLineage => "column-lineage.ndjson",
            GraphFile::Json => "column-lineage.json",
            GraphFile::Csv => "column-lineage.csv",
            GraphFile::Markdown => "column-lineage.md",
            GraphFile::Mermaid => "column-lineage.mmd",
        }
    }

    fn write(self, g: &sqlly_fabric::column_lineage::graph::ColumnGraph) -> String {
        match self {
            GraphFile::OpenLineage => export::openlineage_ndjson(g, &Utc::now().to_rfc3339()),
            GraphFile::Json => format!("{:#}\n", export::graph_json(g)),
            GraphFile::Csv => export::graph_csv(g),
            GraphFile::Markdown => export::graph_markdown(g),
            GraphFile::Mermaid => export::graph_mermaid(g),
        }
    }
}

fn dim(text: impl IntoElement) -> Div {
    div()
        .min_w_0()
        .text_size(px(Theme::font_size_ratio(0.88)))
        .text_color(Theme::text_dim())
        .child(text)
}

/// One line that gives way with an ellipsis.
fn one_line(text: String) -> Div {
    div()
        .min_w_0()
        .overflow_hidden()
        .text_ellipsis()
        .whitespace_nowrap()
        .child(text)
}

impl FabricStudioView {
    /// Items or Columns, first in the header of both.
    pub(super) fn lineage_mode_switch(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let view = cx.entity().downgrade();
        segmented_control(
            "fabric-lineage-mode",
            [
                (false, t("fabric_studio.columns.mode_items")),
                (true, t("fabric_studio.columns.mode_columns")),
            ],
            self.columns.on,
            move |on, _w, cx| {
                let _ = view.update(cx, |this, cx| this.set_columns_mode(on, cx));
            },
        )
    }

    pub(super) fn render_columns(&self, cx: &mut Context<Self>) -> AnyElement {
        let view = cx.entity().downgrade();
        let c = &self.columns;
        let header = self
            .section_header(Section::Lineage, cx)
            .child(self.lineage_mode_switch(cx))
            .child(
                div().w(s(360.0)).min_w(s(160.0)).flex_shrink_1().child(
                    Select::new(&c.table_picker)
                        .small()
                        .placeholder(t("fabric_studio.columns.pick_table"))
                        .disabled(c.tables.is_empty()),
                ),
            )
            .child(
                div().w(s(200.0)).min_w(s(120.0)).flex_shrink_1().child(
                    Select::new(&c.column_picker)
                        .small()
                        .placeholder(t("fabric_studio.columns.pick_column"))
                        .disabled(c.table.is_none()),
                ),
            )
            .child(segmented_control(
                "fabric-columns-dir",
                [
                    (false, t("fabric_studio.columns.dir_impact")),
                    (true, t("fabric_studio.columns.dir_sources")),
                ],
                c.upstream,
                move |up, _w, cx| {
                    let _ = view.update(cx, |this, cx| this.set_columns_upstream(up, cx));
                },
            ))
            .child(div().flex_1())
            .child(self.columns_menu(cx))
            .child(
                Button::new("fabric-columns-docs")
                    .xsmall()
                    .ghost()
                    .icon(IconName::Info)
                    .tooltip(t("fabric_studio.columns.docs_tooltip"))
                    .on_click(|_, _, cx| cx.open_url(COLUMN_DOCS_URL)),
            );

        let body = if let Some((asked, reply)) = c.answer() {
            let rows = entries(reply, c.missing.len(), &c.opened);
            let rows = c.list.sync(asked.clone(), rows);
            gpui::list(
                c.list.state(),
                cx.processor(move |this, ix: usize, _window, cx| match rows.get(ix) {
                    // The list lays each row out on its own, so the row has to
                    // ask for the width.
                    Some(entry) => div()
                        .w_full()
                        .child(this.render_column_entry(*entry, ix, cx))
                        .into_any_element(),
                    None => div().into_any_element(),
                }),
            )
            .size_full()
            .into_any_element()
        } else if c.progress().is_some() && c.graph.is_none() {
            self.render_center_state(
                AppIcon::Loading,
                t("fabric_studio.columns.building_title"),
                t("fabric_studio.columns.building_body"),
                None,
            )
        } else if c.graph.is_none() && c.was_stopped() {
            // The line above says so and offers to read again.
            div().into_any_element()
        } else if c.graph.is_some() && c.tables.is_empty() {
            self.columns_unasked(
                t("fabric_studio.columns.no_tables_title"),
                t("fabric_studio.columns.no_tables_body"),
                cx,
            )
        } else if c.column.is_some() {
            // The answer is being worked out; it takes a moment at most.
            div().into_any_element()
        } else {
            self.columns_unasked(
                t("fabric_studio.columns.pick_title"),
                t("fabric_studio.columns.pick_body"),
                cx,
            )
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .children(self.columns_status(cx))
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }

    /// No question yet: what to do, then what has not been read, since that
    /// is what loading more would change.
    fn columns_unasked(&self, title: String, body: String, cx: &mut Context<Self>) -> AnyElement {
        const SHOWN: usize = 200;
        let missing = self.columns.missing.len();
        div()
            .id("fabric-columns-unasked")
            .size_full()
            .overflow_y_scroll()
            .child(self.render_pane_empty(title, body))
            .when(missing > 0, |d| {
                d.child(self.render_column_entry(Entry::NotRead(missing), 0, cx))
                    .children(
                        (0..missing.min(SHOWN))
                            .map(|i| self.render_column_entry(Entry::Item(i), i + 1, cx)),
                    )
                    .when(missing > SHOWN, |d| {
                        d.child(div().px(s(PAD)).py(s(6.0)).child(tf(
                            "fabric_studio.runs.timeline_more_items",
                            &[("count", &(missing - SHOWN).to_string())],
                        )))
                    })
            })
            .into_any_element()
    }

    /// The line under the header: a build that runs or was stopped, or a
    /// file that could not be read or written.
    fn columns_status(&self, cx: &mut Context<Self>) -> Option<Div> {
        let c = &self.columns;
        let line = |text: String| {
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(s(8.0))
                .px(s(PAD))
                .py(s(6.0))
                .border_b_1()
                .border_color(Theme::border())
                .child(div().min_w_0().whitespace_normal().child(text))
        };
        if let Some((done, total)) = c.progress() {
            return Some(
                line(tf(
                    "fabric_studio.columns.building",
                    &[("done", &done.to_string()), ("total", &total.to_string())],
                ))
                .child(
                    Button::new("fabric-columns-stop")
                        .xsmall()
                        .outline()
                        .label(t("fabric_studio.columns.stop"))
                        .on_click(cx.listener(|this, _, _, cx| this.stop_column_build(cx))),
                ),
            );
        }
        if c.was_stopped() {
            return Some(
                line(t("fabric_studio.columns.stopped")).child(
                    Button::new("fabric-columns-restart")
                        .xsmall()
                        .outline()
                        .label(t("fabric_studio.columns.read_again"))
                        .on_click(cx.listener(|this, _, _, cx| this.restart_column_build(cx))),
                ),
            );
        }
        if c.error.is_none()
            && let Some(why) = c.graph.as_ref().and_then(|g| g.rules_unread())
        {
            return Some(line(tf(
                "fabric_studio.columns.masking_unread",
                &[("reason", why)],
            )));
        }
        c.error.as_ref().map(|e| {
            line(e.clone()).child(
                Button::new("fabric-columns-dismiss")
                    .xsmall()
                    .ghost()
                    .icon(IconName::Close)
                    .tooltip(t("fabric_studio.columns.dismiss"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.columns.error = None;
                        cx.notify();
                    })),
            )
        })
    }

    fn columns_menu(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let view = cx.entity();
        let answered = self.columns.answer().is_some();
        let graph = self.columns.graph.is_some();
        let events = self.columns.events.len();
        Button::new("fabric-columns-menu")
            .small()
            .outline()
            .label(t("fabric_studio.columns.menu"))
            .dropdown_caret(true)
            .dropdown_menu(move |mut menu, _window, _cx| {
                let act = |f: fn(&mut Self, &mut Context<Self>)| {
                    let view = view.clone();
                    move |_: &gpui::ClickEvent, _: &mut Window, cx: &mut App| {
                        view.update(cx, f);
                    }
                };
                menu = menu
                    .item(
                        PopupMenuItem::new(t("fabric_studio.columns.copy_markdown"))
                            .disabled(!answered)
                            .on_click(act(|this, cx| this.copy_column_answer(false, cx))),
                    )
                    .item(
                        PopupMenuItem::new(t("fabric_studio.columns.copy_csv"))
                            .disabled(!answered)
                            .on_click(act(|this, cx| this.copy_column_answer(true, cx))),
                    )
                    .separator();
                if cfg!(not(target_arch = "wasm32")) {
                    menu = menu.item(
                        PopupMenuItem::new(t("fabric_studio.columns.import_events"))
                            .on_click(act(|this, cx| this.import_lineage_events(cx))),
                    );
                    if events > 0 {
                        menu = menu.item(
                            PopupMenuItem::new(tf(
                                "fabric_studio.columns.remove_events",
                                &[("count", &events.to_string())],
                            ))
                            .on_click(act(|this, cx| this.remove_lineage_events(cx))),
                        );
                    }
                    menu = menu.separator();
                }
                for file in GraphFile::ALL {
                    let view = view.clone();
                    let label = tf(
                        if cfg!(target_arch = "wasm32") {
                            "fabric_studio.columns.copy_graph"
                        } else {
                            "fabric_studio.columns.save_graph"
                        },
                        &[("format", file.name())],
                    );
                    menu = menu.item(PopupMenuItem::new(label).disabled(!graph).on_click(
                        move |_, _, cx| {
                            view.update(cx, |this, cx| this.save_column_graph(file, cx));
                        },
                    ));
                }
                menu
            })
    }

    fn copy_column_answer(&mut self, csv: bool, cx: &mut Context<Self>) {
        // An answer from before a change of the masking rules is not copied.
        if self.columns.graph_to_write().is_none() {
            cx.notify();
            return;
        }
        let text = match self.columns.answer() {
            Some((_, Reply::Impact(i))) if csv => export::impact_csv(i),
            Some((_, Reply::Impact(i))) => export::impact_markdown(i),
            Some((_, Reply::Sources(r))) if csv => export::sources_csv(r),
            Some((_, Reply::Sources(r))) => export::sources_markdown(r),
            None => return,
        };
        self.copy(text, "fabric_studio.notices.copied", cx);
    }

    /// Without a file dialog (web build) the graph goes to the clipboard.
    #[cfg(target_arch = "wasm32")]
    fn save_column_graph(&mut self, file: GraphFile, cx: &mut Context<Self>) {
        if let Some(g) = self.columns.graph_to_write() {
            self.copy(file.write(&g), "fabric_studio.notices.copied", cx);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn save_column_graph(&mut self, file: GraphFile, cx: &mut Context<Self>) {
        let dir = crate::results::default_export_directory();
        let rx = cx.prompt_for_new_path(&dir, Some(file.file_name()));
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(path))) = rx.await else {
                return;
            };
            let shown = path.display().to_string();
            // The rules can have changed while the dialog was open.
            let graph = this.update(cx, |this, cx| {
                let graph = this.columns.graph_to_write();
                if graph.is_none() {
                    this.columns.error = Some(tf(
                        "fabric_studio.columns.save_failed",
                        &[
                            ("path", &shown),
                            ("error", &t("fabric_studio.columns.rules_changed")),
                        ],
                    ));
                    cx.notify();
                }
                graph
            });
            let Ok(Some(graph)) = graph else {
                return;
            };
            let saved = cx
                .background_spawn(async move { std::fs::write(&path, file.write(&graph)) })
                .await;
            let _ = this.update(cx, |this, cx| {
                match saved {
                    Ok(()) => {
                        this.columns.error = None;
                        this.notice = Some("fabric_studio.columns.saved");
                    }
                    Err(e) => {
                        this.columns.error = Some(tf(
                            "fabric_studio.columns.save_failed",
                            &[("path", &shown), ("error", &e.to_string())],
                        ));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    #[cfg(target_arch = "wasm32")]
    fn import_lineage_events(&mut self, _cx: &mut Context<Self>) {}

    /// Reads OpenLineage files the user picks. A file that cannot be read
    /// is named; the others are still added.
    #[cfg(not(target_arch = "wasm32"))]
    fn import_lineage_events(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(t("fabric_studio.columns.import_prompt").into()),
        });
        let generation = self.generation;
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let read = cx
                .background_spawn(async move {
                    let mut files = Vec::new();
                    let mut failed = None;
                    for path in paths {
                        let shown = path.display().to_string();
                        let text = std::fs::metadata(&path).and_then(|m| {
                            if m.len() > super::columns::MAX_EVENT_BYTES {
                                return Err(std::io::Error::other(tf(
                                    "fabric_studio.columns.import_too_big",
                                    &[(
                                        "limit",
                                        &(super::columns::MAX_EVENT_BYTES >> 20).to_string(),
                                    )],
                                )));
                            }
                            std::fs::read_to_string(&path)
                        });
                        let wrong = match text {
                            Ok(text) => {
                                let (events, unread) = openlineage::count_events(&text);
                                if events > 0 {
                                    files.push((shown.clone(), text));
                                }
                                match unread {
                                    _ if events == 0 => {
                                        Some(t("fabric_studio.columns.import_no_events"))
                                    }
                                    Some(line) => Some(tf(
                                        "fabric_studio.columns.import_partial",
                                        &[("line", &line.to_string())],
                                    )),
                                    None => None,
                                }
                            }
                            Err(e) => Some(e.to_string()),
                        };
                        if let Some(error) = wrong {
                            failed = Some(tf(
                                "fabric_studio.columns.import_failed",
                                &[("path", &shown), ("error", &error)],
                            ));
                        }
                    }
                    (files, failed)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.generation == generation {
                    this.add_lineage_events(read.0, read.1, cx);
                }
            });
        })
        .detach();
    }

    fn render_column_entry(&self, entry: Entry, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let answer = self.columns.answer().map(|(_, r)| r);
        let hit = |row: Row| match (row, answer) {
            (Row::Hit(i), Some(Reply::Impact(a))) => a.hits.get(i),
            (Row::PossibleHit(i), Some(Reply::Impact(a))) => a.possible.get(i),
            _ => None,
        };
        let source = |row: Row| match (row, answer) {
            (Row::Source(i), Some(Reply::Sources(a))) => a.columns.get(i),
            (Row::PossibleSource(i), Some(Reply::Sources(a))) => a.possible.get(i),
            _ => None,
        };
        match entry {
            Entry::Head => self.render_column_head(answer),
            Entry::Effect(effect, count) => {
                let (title, note) = match effect {
                    Effect::Breaks => (
                        "fabric_studio.columns.breaks_title",
                        "fabric_studio.columns.breaks_note",
                    ),
                    Effect::Changes => (
                        "fabric_studio.columns.changes_title",
                        "fabric_studio.columns.changes_note",
                    ),
                    Effect::Stale => (
                        "fabric_studio.columns.stale_title",
                        "fabric_studio.columns.stale_note",
                    ),
                };
                group_head(t(title), count, Some(t(note))).into_any_element()
            }
            Entry::Sources(count) => {
                group_head(t("fabric_studio.columns.sources_title"), count, None).into_any_element()
            }
            Entry::Possible(count) => group_head(
                t("fabric_studio.columns.possible_title"),
                count,
                Some(t("fabric_studio.columns.possible_note")),
            )
            .into_any_element(),
            Entry::Open(count) => group_head(
                t("fabric_studio.columns.open_title"),
                count,
                Some(t("fabric_studio.columns.open_note")),
            )
            .into_any_element(),
            Entry::Elsewhere(count) => group_head(
                t("fabric_studio.columns.elsewhere_title"),
                count,
                Some(t("fabric_studio.columns.elsewhere_note")),
            )
            .into_any_element(),
            Entry::Comments(count) => group_head(
                t("fabric_studio.columns.comments_title"),
                count,
                Some(t("fabric_studio.columns.comments_note")),
            )
            .into_any_element(),
            Entry::NotRead(count) => self.render_not_read_head(count, cx).into_any_element(),
            Entry::Nothing => div()
                .px(s(PAD))
                .py(s(10.0))
                .max_w(s(680.0))
                .whitespace_normal()
                .child(t(match answer {
                    Some(Reply::Sources(_)) => "fabric_studio.columns.nothing_sources",
                    _ => "fabric_studio.columns.nothing_impact",
                }))
                .into_any_element(),
            Entry::Hit(row, open) => {
                if let Some(h) = hit(row) {
                    self.render_hit(row, open, h, ix, cx)
                } else if let Some(r) = source(row) {
                    self.render_source(row, open, r, ix, cx)
                } else {
                    div().into_any_element()
                }
            }
            Entry::Step(row, i) => hit(row)
                .map(|h| &h.steps)
                .or_else(|| source(row).map(|r| &r.steps))
                .and_then(|steps| steps.get(i))
                .map_or_else(
                    || div().into_any_element(),
                    |step| {
                        let code = if step.expression.is_empty() {
                            self.column_code(step.by, step.line)
                        } else {
                            step.expression.clone()
                        };
                        render_step(step, &code, ix).into_any_element()
                    },
                ),
            Entry::Use(row) => hit(row).map_or_else(
                || div().into_any_element(),
                |h| {
                    let code = self.column_code(h.process, h.line);
                    path_block()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap(s(6.0))
                                .child(h.reads.clone())
                                .child(icon(AppIcon::ChevronRight, Theme::text_dim()))
                                .child(h.label.clone()),
                        )
                        .child(dim(
                            one_line(place(&h.path, h.line, &code)).font_family(mono())
                        ))
                        .into_any_element()
                },
            ),
            Entry::Gap(i) => {
                // One count over both lists.
                let gap = match answer {
                    Some(Reply::Impact(a)) => a.open.iter().chain(&a.elsewhere).nth(i),
                    Some(Reply::Sources(a)) => a.open.iter().chain(&a.elsewhere).nth(i),
                    None => None,
                };
                gap.map_or_else(
                    || div().into_any_element(),
                    |o| {
                        div()
                            .flex()
                            .flex_col()
                            .px(s(PAD))
                            .py(s(4.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(s(10.0))
                                    .child(one_line(o.label.clone()).flex_1())
                                    .child(
                                        div()
                                            .flex_none()
                                            .text_color(Theme::text_dim())
                                            .child(t(column_gap_key(o.reason))),
                                    ),
                            )
                            .child(dim(
                                one_line(place(&o.path, o.line, &o.subject)).font_family(mono())
                            ))
                            .when(o.count > 1, |d| {
                                let more = if o.places.len() < o.count {
                                    ", \u{2026}"
                                } else {
                                    ""
                                };
                                d.child(dim(div().whitespace_normal().child(tf(
                                    "fabric_studio.columns.places",
                                    &[
                                        ("count", &o.count.to_string()),
                                        ("list", &format!("{}{more}", o.places.join(", "))),
                                    ],
                                ))))
                            })
                            .into_any_element()
                    },
                )
            }
            Entry::Item(i) => self.columns.missing.get(i).map_or_else(
                || div().into_any_element(),
                |m| self.render_missing(m, i, cx).into_any_element(),
            ),
            Entry::Foot => div().h(s(16.0)).into_any_element(),
        }
    }

    /// The question in words, and what weakens every answer to it.
    fn render_column_head(&self, answer: Option<&Reply>) -> AnyElement {
        let Some(answer) = answer else {
            return div().into_any_element();
        };
        let (table, column, coverage, listed, named) = match answer {
            Reply::Impact(a) => (&a.table, &a.column, &a.coverage, a.listed, a.named),
            Reply::Sources(a) => (&a.table, &a.column, &a.coverage, true, a.named),
        };
        let mut notes = vec![tf(
            "fabric_studio.columns.coverage",
            &[
                ("inspected", &coverage.inspected.to_string()),
                ("total", &coverage.total.to_string()),
            ],
        )];
        if !named {
            notes.push(t("fabric_studio.columns.unnamed"));
        } else if !listed {
            notes.push(t("fabric_studio.columns.unlisted"));
        }
        if coverage.truncated {
            notes.push(t("fabric_studio.columns.truncated"));
        }
        div()
            .flex()
            .flex_col()
            .gap(s(2.0))
            .px(s(PAD))
            .pt(s(12.0))
            .pb(s(4.0))
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .whitespace_normal()
                    .child(format!("{table} \u{203a} {column}")),
            )
            .children(
                notes
                    .into_iter()
                    .map(|n| dim(n).max_w(s(680.0)).whitespace_normal()),
            )
            .into_any_element()
    }

    fn render_hit(
        &self,
        row: Row,
        open: bool,
        h: &Hit,
        ix: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut detail = vec![tf(
            "fabric_studio.columns.reads",
            &[("column", h.reads.as_str())],
        )];
        if !h.stops_refreshing.is_empty() {
            detail.push(tf(
                "fabric_studio.columns.stops",
                &[("tables", &h.stops_refreshing.join(", "))],
            ));
        }
        let process = h.process;
        let line = h.line;
        let code = self.code_button(process, line, ix, cx);
        self.render_openable(
            (row, open, ix),
            h.label.clone(),
            t(kind_key(h.kind)),
            h.evidence,
            detail.join(" \u{00b7} "),
            code,
            cx,
        )
    }

    fn render_source(
        &self,
        row: Row,
        open: bool,
        r: &Reached,
        ix: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let kind = if r.origin {
            t("fabric_studio.columns.origin")
        } else {
            String::new()
        };
        let detail = t(usage_key(r.usage));
        self.render_openable(
            (row, open, ix),
            r.label.clone(),
            kind,
            r.evidence,
            detail,
            None,
            cx,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_openable(
        &self,
        (row, open, ix): (Row, bool, usize),
        label: String,
        kind: String,
        evidence: Evidence,
        detail: String,
        action: Option<Button>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let ring = self.list_focused && self.columns.cursor == Some(row);
        let (word, tip) = evidence_key(evidence);
        div()
            .id(("fabric-column-row", ix))
            .flex()
            .flex_row()
            .items_start()
            .gap(s(8.0))
            .px(s(PAD))
            .py(s(4.0))
            .border_1()
            .border_color(focus_ring(ring))
            .cursor_pointer()
            .hover(|st| st.bg(Theme::row_hover()))
            .on_click(cx.listener(move |this, _, window, cx| {
                window.focus(&this.focus_handle, cx);
                this.toggle_column_row(Some(row));
                cx.notify();
            }))
            .child(div().pt(s(3.0)).child(icon(
                if open {
                    AppIcon::ChevronDown
                } else {
                    AppIcon::ChevronRight
                },
                Theme::text_dim(),
            )))
            .child(
                div()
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
                            .child(one_line(label).flex_1().min_w(s(120.0)))
                            .child(div().flex_none().text_color(Theme::text_dim()).child(kind))
                            .child(
                                div()
                                    .id(("fabric-column-evidence", ix))
                                    .flex_none()
                                    .w(s(130.0))
                                    .child(t(word))
                                    .tooltip(move |window, cx| {
                                        Tooltip::new(t(tip)).build(window, cx)
                                    }),
                            ),
                    )
                    .child(dim(one_line(detail))),
            )
            // Keeps the evidence column in line whether or not a row has
            // code to open.
            .child(div().w(s(76.0)).pt(s(2.0)).flex_none().children(action))
            .into_any_element()
    }

    /// Opens the code a row comes from: the definition at its line, or the
    /// SQL in a new tab where the catalog gave it.
    fn code_button(
        &self,
        process: u32,
        line: u32,
        ix: usize,
        cx: &mut Context<Self>,
    ) -> Option<Button> {
        let p = self
            .columns
            .graph
            .as_ref()?
            .processes
            .get(process as usize)?;
        let button = Button::new(("fabric-column-code", ix))
            .xsmall()
            .outline()
            .label(t("fabric_studio.columns.open_code"));
        if p.path.is_empty() {
            let sql = self.columns.module_text(self.state.is_sample(), process)?;
            return Some(button.on_click(cx.listener(move |_, _, _, cx| {
                cx.stop_propagation();
                cx.emit(FabricStudioEvent::OpenSqlInNewTab(sql.clone()));
            })));
        }
        let (item, path) = (p.item.clone()?, p.path.clone());
        let holds = self
            .state
            .definitions
            .get(&item)
            .and_then(Load::ready)
            .is_some_and(|d| d.parts.iter().any(|part| part.path == path));
        holds.then(|| {
            button.on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.state.select_item(item.clone());
                this.select_section(Section::Definition, cx);
                this.jump_to_definition_line(path.clone(), line as usize, window, cx);
            }))
        })
    }

    /// "Not read", with the button that loads more definitions when the
    /// selected workspace has some.
    fn render_not_read_head(&self, count: usize, cx: &mut Context<Self>) -> Div {
        let head = group_head(
            t("fabric_studio.columns.not_read_title"),
            count,
            Some(t("fabric_studio.columns.not_read_note")),
        );
        if !matches!(self.state.mode, Mode::Live { .. }) {
            return head;
        }
        let Some(ws) = self.state.selected.as_ref().map(|k| &k.workspace_id) else {
            return head.child(dim(t("fabric_studio.columns.select_workspace")));
        };
        let loadable = self.state.lineage_loadable(ws).len();
        let loading = self.state.progress.lineage;
        head.child(
            div()
                .pt(s(4.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(s(8.0))
                .when(loadable > 0, |d| {
                    let count = loadable.min(LINEAGE_LOAD_BUDGET).to_string();
                    d.child(primary_button(
                        Button::new("fabric-columns-load")
                            .small()
                            .label(tf(
                                "fabric_studio.lineage.load_remaining",
                                &[("count", count.as_str())],
                            ))
                            .on_click(
                                cx.listener(|this, _, _, cx| this.load_lineage_definitions(cx)),
                            ),
                        loading.is_some(),
                    ))
                })
                .when_some(loading, |d, (done, total)| {
                    d.child(disabled_reason(tf(
                        "fabric_studio.lineage.loading_progress",
                        &[("done", &done.to_string()), ("total", &total.to_string())],
                    )))
                }),
        )
    }

    fn render_missing(&self, m: &Missing, ix: usize, cx: &mut Context<Self>) -> Div {
        let item = m.key.as_ref().and_then(|k| self.state.item(k));
        let store = item.is_some_and(|i| {
            matches!(
                i.item_type,
                ItemType::Warehouse | ItemType::SqlEndpoint | ItemType::SqlDatabase
            )
        });
        let read = m.key.as_ref().and_then(|k| self.columns.sql.get(k));
        let reading = matches!(read, Some(SqlRead::Reading(_)));
        let reason = match read {
            _ if reading => t("fabric_studio.columns.reading_sql"),
            Some(SqlRead::Failed(message)) => tf(
                "fabric_studio.columns.read_sql_failed",
                &[("message", message.as_str())],
            ),
            _ if !m.reason.is_empty() => m.reason.clone(),
            _ if self.state.is_sample() => t("fabric_studio.lineage.gap_no_sample"),
            _ if store => t("fabric_studio.columns.sql_not_read"),
            _ => t("fabric_studio.lineage.gap_not_loaded"),
        };
        let button = (store && matches!(self.state.mode, Mode::Live { .. }))
            .then(|| m.key.clone())
            .flatten()
            .map(|key| {
                let button = Button::new(("fabric-columns-sql", ix)).xsmall().outline();
                if reading {
                    button
                        .label(t("fabric_studio.columns.stop"))
                        .on_click(cx.listener(move |this, _, _, cx| this.stop_store_sql(&key, cx)))
                } else {
                    button
                        .label(t("fabric_studio.columns.read_sql"))
                        .tooltip(t("fabric_studio.columns.read_sql_tooltip"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.read_store_sql(key.clone(), cx);
                        }))
                }
            });
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(s(10.0))
            .min_h(px(Theme::row_height()))
            .px(s(PAD))
            .child(icon(
                item.map_or(AppIcon::Lock, |i| item_icon(&i.item_type)),
                Theme::text_dim(),
            ))
            .child(one_line(m.label.clone()).flex_1().min_w(s(120.0)))
            .child(
                div()
                    .min_w_0()
                    .max_w(s(460.0))
                    .whitespace_normal()
                    .text_color(Theme::text_dim())
                    .child(reason),
            )
            .children(button)
    }
}

/// A group's title and count over a hairline, and what the group means.
fn group_head(title: String, count: usize, note: Option<String>) -> Div {
    div()
        .flex()
        .flex_col()
        .pt(s(12.0))
        .px(s(PAD))
        .pb(s(6.0))
        .border_b_1()
        .border_color(Theme::border())
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(s(6.0))
                .font_weight(FontWeight::SEMIBOLD)
                .child(title)
                .child(
                    div()
                        .font_weight(FontWeight::NORMAL)
                        .text_color(Theme::text_dim())
                        .child(count.to_string()),
                ),
        )
        .children(note.map(|n| dim(n).max_w(s(680.0)).whitespace_normal()))
}

/// `pipeline-content.json:12  @item().name`
fn place(path: &str, line: u32, code: &str) -> String {
    let at = if path.is_empty() {
        tf("fabric_studio.columns.line", &[("line", &line.to_string())])
    } else {
        format!("{path}:{line}")
    };
    if code.is_empty() {
        at
    } else {
        format!("{at}  {code}")
    }
}

/// One link of an opened row's path.
fn render_step(step: &Step, code: &str, ix: usize) -> impl IntoElement {
    let (word, tip) = evidence_key(step.evidence);
    let usage = step.usage.map(|u| t(usage_key(u))).unwrap_or_default();
    path_block()
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(s(6.0))
                .child(step.from.clone())
                .child(icon(AppIcon::ChevronRight, Theme::text_dim()))
                .child(step.to.clone()),
        )
        .child(
            dim(format!(
                "{} \u{00b7} {usage} \u{00b7} {}",
                t(word),
                step.process
            ))
            .id(("fabric-column-step", ix))
            .whitespace_normal()
            .tooltip(move |window, cx| Tooltip::new(t(tip)).build(window, cx)),
        )
        .child(dim(
            one_line(place(&step.path, step.line, code)).font_family(mono())
        ))
}

/// The indented block under an opened row.
fn path_block() -> Div {
    div()
        .flex()
        .flex_col()
        .ml(s(PAD + INDENT))
        .mr(s(PAD))
        .pl(s(12.0))
        .py(s(3.0))
        .border_l_1()
        .border_color(Theme::border())
}
