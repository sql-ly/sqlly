//! Graph Index Advisor pane (feature 19): ranked index suggestions for a
//! property graph's edge tables (and the vertex keys hops look up), with
//! the endpoints that are already indexed and by which index.
//!
//! The pane reads the existing indexes and the table row counts, then asks
//! `sqlly_intel::graph::index_advisor::advise` to rank the engine's advice.
//! It never runs DDL: "Open selected in editor" sends the chosen statements
//! to a new editor tab pinned to this connection.

use std::collections::BTreeSet;
use std::rc::Rc;

use gpui::{
    AnyElement, EventEmitter, FocusHandle, IntoElement, ParentElement, Render, Styled, Window, div,
    px,
};
use gpui_component::Disableable as _;
use gpui_component::button::Button;
use gpui_component::checkbox::Checkbox;
use sqlly_intel::graph::catalog::CatalogResult;
use sqlly_intel::graph::index_advisor::{
    AdviceNote, AdvicePriority, AdvisorInput, AdvisorReport, CatalogIndex,
    EXISTING_INDEXES_QUERY_ID, PlanEvidence, RankedAdvice, advice_script, advise,
    existing_indexes_query, parse_existing_indexes,
};
use sqlly_intel::graph::stats::{StatsResult, StatsRows, aggregate_stats};
use sqlly_intel::graph::{IndexReason, StatsKind, graph_engine};

use super::stats_panel::{
    GraphChoice, discover_graphs, fmt_count, refresh_label, render_picker, run_sequence,
    section_heading, status_line,
};
use crate::dialog::{Dialog, DialogFrame};
use crate::theme::Theme;
use crate::tool_dialog::{ToolDialogContext, ToolDialogEvent};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Discovering,
    Choosing,
    Ready,
}

pub struct GraphIndexAdvisorPane {
    context: ToolDialogContext,
    phase: Phase,
    choices: Vec<GraphChoice>,
    selected: Option<usize>,
    report: Option<AdvisorReport>,
    /// Edge reads from the plan the advisor was opened from, if any.
    evidence: Vec<PlanEvidence>,
    /// Indexes into `report.suggestions` the user wants scripted.
    chosen: BTreeSet<usize>,
    /// The selection as proposed or last sent to the editor.
    saved_choice: BTreeSet<usize>,
    running: bool,
    generation: u64,
    focus_handle: FocusHandle,
    frame: DialogFrame,
    windowed: bool,
}

impl EventEmitter<ToolDialogEvent> for GraphIndexAdvisorPane {}

/// The graphs whose edge tables a plan read, when the plan says anything:
/// opening the advisor from a plan should land on that plan's graph.
fn graphs_for_evidence(choices: &[GraphChoice], evidence: &[PlanEvidence]) -> Vec<usize> {
    if evidence.is_empty() {
        return Vec::new();
    }
    choices
        .iter()
        .enumerate()
        .filter(|(_, c)| {
            evidence.iter().any(|ev| {
                c.graph
                    .edge_tables
                    .iter()
                    .any(|e| e.table.name.eq_ignore_ascii_case(&ev.table.name))
            })
        })
        .map(|(i, _)| i)
        .collect()
}

/// Suggestions worth scripting by default: everything but low priority.
fn default_choice(report: &AdvisorReport) -> BTreeSet<usize> {
    report
        .suggestions
        .iter()
        .enumerate()
        .filter(|(_, s)| s.priority != AdvicePriority::Low)
        .map(|(i, _)| i)
        .collect()
}

/// Build the report from the catalog query's rows (if it ran) and the row
/// counts the stats queries returned.
fn build_report(
    choice: &GraphChoice,
    existing: Option<&[CatalogIndex]>,
    counts: &[StatsResult],
    evidence: &[PlanEvidence],
) -> AdvisorReport {
    let stats = aggregate_stats(&choice.graph, counts);
    let row_counts: Vec<(String, u64)> = stats
        .vertex_tables
        .iter()
        .filter_map(|v| Some((v.alias.clone(), v.count?)))
        .chain(
            stats
                .edge_tables
                .iter()
                .filter_map(|e| Some((e.alias.clone(), e.count?))),
        )
        .collect();
    advise(
        graph_engine(choice.target),
        AdvisorInput {
            graph: &choice.graph,
            existing,
            row_counts: &row_counts,
            plan_evidence: evidence,
        },
    )
}

impl GraphIndexAdvisorPane {
    pub fn new(
        context: ToolDialogContext,
        preset: Option<GraphChoice>,
        evidence: Vec<PlanEvidence>,
        cx: &mut gpui::Context<Self>,
    ) -> Self {
        let mut this = Self {
            context,
            phase: Phase::Discovering,
            choices: Vec::new(),
            selected: None,
            report: None,
            evidence,
            chosen: BTreeSet::new(),
            saved_choice: BTreeSet::new(),
            running: false,
            generation: 0,
            focus_handle: cx.focus_handle(),
            frame: DialogFrame::new(Theme::scaled(820.0), Theme::scaled(600.0)),
            windowed: false,
        };
        match preset {
            Some(choice) => {
                this.choices = vec![choice];
                this.pick(0, cx);
            }
            None => {
                let generation = this.generation;
                discover_graphs(&this.context, cx, move |this: &mut Self, found, cx| {
                    if this.generation != generation {
                        return;
                    }
                    this.choices = found;
                    let matching = graphs_for_evidence(&this.choices, &this.evidence);
                    if this.choices.len() == 1 {
                        this.pick(0, cx);
                    } else if matching.len() == 1 {
                        this.pick(matching[0], cx);
                    } else {
                        this.phase = Phase::Choosing;
                    }
                    cx.notify();
                });
            }
        }
        this
    }

    fn choice(&self) -> Option<&GraphChoice> {
        self.choices.get(self.selected?)
    }

    fn pick(&mut self, index: usize, cx: &mut gpui::Context<Self>) {
        self.selected = Some(index);
        self.phase = Phase::Ready;
        self.refresh(cx);
    }

    fn refresh(&mut self, cx: &mut gpui::Context<Self>) {
        let Some(choice) = self.choice().cloned() else {
            return;
        };
        self.generation += 1;
        let generation = self.generation;
        self.running = true;
        self.report = None;
        let catalog = existing_indexes_query(choice.target, &choice.graph);
        let counts: Vec<_> = graph_engine(choice.target)
            .stats_queries(&choice.graph)
            .into_iter()
            .filter(|q| {
                matches!(
                    q.kind,
                    StatsKind::VertexCount { .. } | StatsKind::EdgeCount { .. }
                )
            })
            .collect();
        let offset = usize::from(catalog.is_some());
        let mut queries: Vec<String> = catalog.iter().map(|q| q.text.clone()).collect();
        queries.extend(counts.iter().map(|q| q.sql.clone()));
        let kinds: Vec<StatsKind> = counts.iter().map(|q| q.kind.clone()).collect();
        let existing: Rc<std::cell::RefCell<Option<Vec<CatalogIndex>>>> = Rc::default();
        let results: Rc<std::cell::RefCell<Vec<StatsResult>>> = Rc::default();
        let evidence = self.evidence.clone();
        let (each_existing, each_results) = (existing.clone(), results.clone());
        run_sequence(
            &self.context,
            queries,
            cx,
            Rc::new(move |this: &mut Self, index, result, _| {
                if this.generation != generation {
                    return false;
                }
                if index < offset {
                    if let Ok(set) = result {
                        let r = CatalogResult {
                            id: EXISTING_INDEXES_QUERY_ID,
                            columns: &set.columns,
                            rows: &set.rows,
                        };
                        *each_existing.borrow_mut() = Some(parse_existing_indexes(&r));
                    }
                } else {
                    each_results.borrow_mut().push(StatsResult {
                        kind: kinds[index - offset].clone(),
                        outcome: result.map(|set| StatsRows {
                            columns: set.columns,
                            rows: set.rows,
                        }),
                    });
                }
                true
            }),
            Box::new(move |this: &mut Self, cx| {
                if this.generation != generation {
                    return;
                }
                let report = build_report(
                    &choice,
                    existing.borrow().as_deref(),
                    &results.borrow(),
                    &evidence,
                );
                this.chosen = default_choice(&report);
                this.saved_choice.clone_from(&this.chosen);
                this.report = Some(report);
                this.running = false;
                cx.notify();
            }),
        );
        cx.notify();
    }

    fn open_selected(&mut self, cx: &mut gpui::Context<Self>) {
        let Some(report) = &self.report else {
            return;
        };
        let picked: Vec<&RankedAdvice> = self
            .chosen
            .iter()
            .filter_map(|i| report.suggestions.get(*i))
            .collect();
        if picked.is_empty() {
            return;
        }
        cx.emit(ToolDialogEvent::ScriptToEditorForProfile {
            sql: advice_script(&picked),
            profile: Box::new(self.context.profile.clone()),
        });
        self.saved_choice.clone_from(&self.chosen);
        cx.notify();
    }

    fn close(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) {
        if self.windowed {
            window.remove_window();
        } else {
            cx.emit(ToolDialogEvent::Close);
        }
    }

    fn render_report(&self, report: &AdvisorReport, cx: &mut gpui::Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let mut out = div().flex().flex_col().gap(px(s(6.0)));
        if report.existing_unknown {
            out = out.child(
                div()
                    .whitespace_normal()
                    .text_color(Theme::warning())
                    .child(crate::localization::text(
                        "graph.index_advisor.existing_unknown",
                    )),
            );
        }
        out = out.child(section_heading(crate::localization::text(
            "graph.index_advisor.suggestions_heading",
        )));
        if report.suggestions.is_empty() {
            out = out.child(
                div()
                    .text_color(Theme::text_dim())
                    .child(crate::localization::text("graph.index_advisor.none_needed")),
            );
        }
        for (i, sug) in report.suggestions.iter().enumerate() {
            let checked = self.chosen.contains(&i);
            let notes: Vec<String> = sug.notes.iter().map(note_text).collect();
            let entity = cx.entity();
            out = out.child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(s(8.0)))
                    .py(px(s(6.0)))
                    .border_b_1()
                    .border_color(Theme::border())
                    .child(
                        Checkbox::new(("graph-index-pick", i))
                            .checked(checked)
                            .on_click(move |on: &bool, _, app| {
                                let on = *on;
                                entity.update(app, |this, cx| {
                                    if on {
                                        this.chosen.insert(i);
                                    } else {
                                        this.chosen.remove(&i);
                                    }
                                    cx.notify();
                                });
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .gap(px(s(2.0)))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .gap(px(s(8.0)))
                                    .child(
                                        div()
                                            .text_color(priority_color(sug.priority))
                                            .child(priority_text(sug.priority)),
                                    )
                                    .child(div().text_color(Theme::text()).child(format!(
                                        "{} ({}) · {}",
                                        sug.advice.table.display(),
                                        sug.advice.columns.join(", "),
                                        reason_text(sug.advice.reason)
                                    ))),
                            )
                            .child(
                                div()
                                    .whitespace_normal()
                                    .text_size(px(Theme::font_size_ratio(0.82)))
                                    .text_color(Theme::text_dim())
                                    .child(notes.join(" · ")),
                            )
                            .child(
                                div()
                                    .whitespace_normal()
                                    .font_family(Theme::editor_font_family())
                                    .text_size(px(Theme::font_size_ratio(0.85)))
                                    .text_color(Theme::text())
                                    .child(sug.advice.ddl.clone()),
                            ),
                    ),
            );
        }
        if !report.covered.is_empty() {
            out = out.child(section_heading(crate::localization::text(
                "graph.index_advisor.covered_heading",
            )));
            for c in &report.covered {
                let by = match &c.index {
                    Some(name) => crate::localization::format(
                        "graph.index_advisor.covered_by",
                        &[("index", name)],
                    ),
                    None => crate::localization::text("graph.index_advisor.covered"),
                };
                out = out.child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(s(12.0)))
                        .child(div().text_color(Theme::text()).child(format!(
                            "{} ({}) · {}",
                            c.table.display(),
                            c.columns.join(", "),
                            reason_text(c.reason)
                        )))
                        .child(div().text_color(Theme::success()).child(by)),
                );
            }
        }
        out.into_any_element()
    }
}

fn priority_text(p: AdvicePriority) -> String {
    crate::localization::text(match p {
        AdvicePriority::High => "graph.index_advisor.priority_high",
        AdvicePriority::Medium => "graph.index_advisor.priority_medium",
        AdvicePriority::Low => "graph.index_advisor.priority_low",
    })
}

fn priority_color(p: AdvicePriority) -> gpui::Hsla {
    match p {
        AdvicePriority::High => Theme::error(),
        AdvicePriority::Medium => Theme::warning(),
        AdvicePriority::Low => Theme::text_dim(),
    }
}

fn reason_text(r: IndexReason) -> String {
    crate::localization::text(match r {
        IndexReason::EdgeSource => "graph.index_advisor.reason_edge_source",
        IndexReason::EdgeDestination => "graph.index_advisor.reason_edge_destination",
        IndexReason::VertexKey => "graph.index_advisor.reason_vertex_key",
    })
}

fn note_text(n: &AdviceNote) -> String {
    match n {
        AdviceNote::TraversalSource => {
            crate::localization::text("graph.index_advisor.note_traversal_source")
        }
        AdviceNote::TraversalDestination => {
            crate::localization::text("graph.index_advisor.note_traversal_destination")
        }
        AdviceNote::VertexKeyLookup => {
            crate::localization::text("graph.index_advisor.note_vertex_key_lookup")
        }
        AdviceNote::TableRows(rows) => crate::localization::format(
            "graph.index_advisor.note_table_rows",
            &[("rows", &fmt_count(*rows))],
        ),
        AdviceNote::NoIndexOnTable => {
            crate::localization::text("graph.index_advisor.note_no_index_on_table")
        }
        AdviceNote::FullScanInPlan { hop: Some(hop) } => crate::localization::format(
            "graph.index_advisor.note_full_scan_in_plan_hop",
            &[("hop", &hop.to_string())],
        ),
        AdviceNote::FullScanInPlan { hop: None } => {
            crate::localization::text("graph.index_advisor.note_full_scan_in_plan")
        }
    }
}

impl gpui::Focusable for GraphIndexAdvisorPane {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for GraphIndexAdvisorPane {
    fn render(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        let s = Theme::scaled;
        let body: AnyElement = match self.phase {
            Phase::Discovering => {
                status_line(crate::localization::text("graph.stats.loading_graphs"))
            }
            Phase::Choosing if self.choices.is_empty() => {
                status_line(crate::localization::text("graph.stats.no_graphs"))
            }
            Phase::Choosing => render_picker(
                "graph-index-advisor-pick",
                &self.choices,
                cx,
                |this, i, cx| this.pick(i, cx),
            ),
            Phase::Ready => {
                let header = self.choice().map(|c| {
                    div()
                        .text_size(px(Theme::font_size_ratio(1.1)))
                        .text_color(Theme::text())
                        .child(c.title())
                });
                let content = match &self.report {
                    Some(report) => {
                        let report = report.clone();
                        self.render_report(&report, cx)
                    }
                    None => status_line(crate::localization::text("graph.index_advisor.loading")),
                };
                div()
                    .flex()
                    .flex_col()
                    .gap(px(s(8.0)))
                    .children(header)
                    .child(content)
                    .into_any_element()
            }
        };
        let focus_handle = self.focus_handle.clone();
        let dirty = self.chosen != self.saved_choice;
        self.frame.set_dirty(dirty);
        let mut dialog = Dialog::new("graph-index-advisor-pane", |this: &mut Self| {
            &mut this.frame
        })
        .title(crate::localization::format(
            "graph.index_advisor.title",
            &[("connection", &self.context.profile.name)],
        ))
        .easy_close(true)
        .key_context("GraphIndexAdvisorPane")
        .track_focus(&focus_handle)
        .windowed(self.windowed)
        .on_close(|this, window, cx| this.close(window, cx))
        .child(body);
        if self.phase == Phase::Ready {
            dialog = dialog
                .leading_button(
                    Button::new("graph-index-open")
                        .label(crate::localization::text(
                            "graph.index_advisor.open_selected",
                        ))
                        .disabled(self.chosen.is_empty() || self.report.is_none())
                        .on_click(cx.listener(|this, _, _, cx| this.open_selected(cx))),
                )
                .leading_button(
                    Button::new("graph-index-refresh")
                        .label(refresh_label())
                        .disabled(self.running)
                        .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                );
        }
        dialog.build(self, window, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::event::CellValue;
    use sqlly_intel::graph::GraphTarget;
    use sqlly_lang::graph::GraphDialect;
    use sqlly_lang::graph::model::sample_social_graph;

    fn choice() -> GraphChoice {
        GraphChoice {
            graph: sample_social_graph(),
            target: GraphTarget::Native(GraphDialect::PgPgq),
        }
    }

    #[test]
    fn report_uses_counts_and_catalog() {
        let counts = vec![StatsResult {
            kind: StatsKind::EdgeCount {
                edge_table: "knows".into(),
            },
            outcome: Ok(StatsRows {
                columns: vec![],
                rows: vec![vec![CellValue::I64(500_000)]],
            }),
        }];
        let report = build_report(&choice(), Some(&[]), &counts, &[]);
        assert!(!report.existing_unknown);
        let top = &report.suggestions[0];
        assert_eq!(top.element, "knows");
        assert_eq!(top.priority, AdvicePriority::High);
        let chosen = default_choice(&report);
        assert!(chosen.contains(&0));
        let unknown = build_report(&choice(), None, &[], &[]);
        assert!(unknown.existing_unknown);
    }

    #[test]
    fn plan_evidence_picks_the_graph_that_owns_the_table() {
        let mut other = choice();
        other.graph.name = "other".into();
        other.graph.edge_tables.retain(|e| e.alias != "likes");
        let choices = vec![other, choice()];
        let ev = |table: &str| PlanEvidence {
            table: sqlly_lang::graph::TableRef::new(None, table),
            full_scan: true,
            rows: None,
            hop: Some(1),
        };
        assert_eq!(graphs_for_evidence(&choices, &[ev("LIKES")]), vec![1]);
        assert_eq!(graphs_for_evidence(&choices, &[ev("knows")]), vec![0, 1]);
        assert!(graphs_for_evidence(&choices, &[]).is_empty());
    }

    #[test]
    fn every_note_has_text() {
        for n in [
            AdviceNote::TraversalSource,
            AdviceNote::TraversalDestination,
            AdviceNote::VertexKeyLookup,
            AdviceNote::TableRows(1234),
            AdviceNote::NoIndexOnTable,
            AdviceNote::FullScanInPlan { hop: Some(2) },
            AdviceNote::FullScanInPlan { hop: None },
        ] {
            let t = note_text(&n);
            assert!(!t.is_empty() && !t.contains('{'), "{t}");
        }
    }

    #[gpui::test]
    fn preset_graph_reaches_a_report(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let context =
            crate::tool_dialog::unreachable_tool_context(sqlly_core::DatabaseType::Postgres);
        let (view, cx) = cx.add_window_view(|_window, cx| {
            GraphIndexAdvisorPane::new(context, Some(choice()), Vec::new(), cx)
        });
        cx.run_until_parked();
        view.read_with(cx, |pane, _| {
            assert_eq!(pane.phase, Phase::Ready);
            // Every query failed (unreachable server): the catalog is unknown
            // and the advice still lists every edge endpoint.
            let report = pane.report.as_ref().expect("report");
            assert!(report.existing_unknown);
            assert_eq!(report.suggestions.len(), 8);
            assert!(!pane.running);
        });
    }
}
