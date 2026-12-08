//! Graph Statistics pane (feature 20): vertex and edge counts, the
//! out-degree distribution per edge table, top hubs, orphans and what
//! stands out, for one property graph.
//!
//! The pane runs the engine's read-only `stats_queries` one at a time and
//! re-aggregates (`sqlly_intel::graph::stats::aggregate_stats`) as each one
//! returns, so numbers fill in progressively. It also holds the graph
//! picker the Index Advisor shares ([`discover_graphs`]): the graphs come
//! from the catalog queries of every graph dialect the engine could speak;
//! a dialect whose catalog query fails (no AGE extension, an older server)
//! is skipped.

use std::cell::RefCell;
use std::rc::Rc;

use gpui::{
    AnyElement, EventEmitter, FocusHandle, IntoElement, ParentElement, Render, Styled, Window, div,
    px, relative,
};
use gpui_component::Disableable as _;
use gpui_component::button::Button;
use sqlly_core::DatabaseType;
use sqlly_intel::graph::catalog::CatalogResult;
use sqlly_intel::graph::stats::{
    GraphStats, StatsInsight, StatsResult, StatsRows, aggregate_stats, stats_script,
};
use sqlly_intel::graph::{GraphTarget, StatsQuery, graph_engine};
use sqlly_lang::graph::{GraphDialect, GraphProbe, PropertyGraph, resolve_graph_profile};

use crate::dialog::{Dialog, DialogFrame};
use crate::theme::Theme;
use crate::tool_dialog::{ToolDialogContext, ToolDialogEvent, ToolQuerySet};

// ---- shared graph discovery ---------------------------------------------------

/// A graph the user can pick, with the target its SQL is generated for.
#[derive(Clone, Debug, PartialEq)]
pub struct GraphChoice {
    pub graph: PropertyGraph,
    pub target: GraphTarget,
}

impl GraphChoice {
    pub fn title(&self) -> String {
        let name = self.graph.qualified_name().display();
        match self.target {
            GraphTarget::Native(d) => format!("{name} · {}", d.display_name()),
            GraphTarget::Relational(_) => name,
        }
    }
}

/// Every native graph dialect `db` could speak, most specific first. The
/// catalog decides which are really there.
pub fn candidate_targets(db: DatabaseType) -> Vec<GraphTarget> {
    let probe = GraphProbe {
        server_version: Some("999"),
        extensions: &["age", "duckpgq", "falkordb"],
    };
    resolve_graph_profile(db, &probe)
        .dialects
        .into_iter()
        .map(GraphTarget::Native)
        .collect()
}

type Each<V> =
    Rc<dyn Fn(&mut V, usize, Result<ToolQuerySet, String>, &mut gpui::Context<V>) -> bool>;
type Done<V> = Box<dyn FnOnce(&mut V, &mut gpui::Context<V>)>;

/// Run `queries` one after another on the dialog's route. `each` sees every
/// result and returns `false` to stop (a newer run replaced this one);
/// `done` runs after the last.
pub fn run_sequence<V: 'static>(
    context: &ToolDialogContext,
    queries: Vec<String>,
    cx: &mut gpui::Context<V>,
    each: Each<V>,
    done: Done<V>,
) {
    step(context.clone(), Rc::new(queries), 0, cx, each, done);
}

fn step<V: 'static>(
    context: ToolDialogContext,
    queries: Rc<Vec<String>>,
    index: usize,
    cx: &mut gpui::Context<V>,
    each: Each<V>,
    done: Done<V>,
) {
    let Some(sql) = queries.get(index).cloned() else {
        cx.spawn(async move |this, cx| {
            this.update(cx, |view, cx| done(view, cx)).ok();
        })
        .detach();
        return;
    };
    let next = context.clone();
    crate::tool_dialog::run_query(&context, sql, cx, move |view, outcome, cx| {
        let result = match outcome.error {
            Some(error) => Err(error),
            None => Ok(outcome.sets.into_iter().next().unwrap_or_default()),
        };
        if each(view, index, result, cx) {
            step(next, queries, index + 1, cx, each, done);
        }
    });
}

/// Load the property graphs the connection has, trying each candidate
/// dialect's catalog in turn. `on_done` gets them all (possibly none).
pub fn discover_graphs<V: 'static>(
    context: &ToolDialogContext,
    cx: &mut gpui::Context<V>,
    on_done: impl FnOnce(&mut V, Vec<GraphChoice>, &mut gpui::Context<V>) + 'static,
) {
    let targets = candidate_targets(context.profile.database_type);
    discover_from(
        context.clone(),
        targets,
        0,
        Vec::new(),
        cx,
        Box::new(on_done),
    );
}

type Found<V> = Box<dyn FnOnce(&mut V, Vec<GraphChoice>, &mut gpui::Context<V>)>;

fn discover_from<V: 'static>(
    context: ToolDialogContext,
    targets: Vec<GraphTarget>,
    index: usize,
    found: Vec<GraphChoice>,
    cx: &mut gpui::Context<V>,
    on_done: Found<V>,
) {
    let Some(target) = targets.get(index).copied() else {
        cx.spawn(async move |this, cx| {
            this.update(cx, |view, cx| on_done(view, found, cx)).ok();
        })
        .detach();
        return;
    };
    let engine = graph_engine(target);
    let queries = engine.list_graphs_queries();
    if queries.is_empty() {
        discover_from(context, targets, index + 1, found, cx, on_done);
        return;
    }
    let ids: Vec<String> = queries.iter().map(|q| q.id.clone()).collect();
    let sets: Rc<RefCell<Vec<Option<ToolQuerySet>>>> = Rc::new(RefCell::new(Vec::new()));
    let failed = Rc::new(RefCell::new(false));
    let each_sets = sets.clone();
    let each_failed = failed.clone();
    let next_context = context.clone();
    run_sequence(
        &context,
        queries.into_iter().map(|q| q.text).collect(),
        cx,
        Rc::new(move |_, _, result, _| match result {
            Ok(set) => {
                each_sets.borrow_mut().push(Some(set));
                true
            }
            Err(_) => {
                // This dialect is not installed here; move on.
                *each_failed.borrow_mut() = true;
                each_sets.borrow_mut().push(None);
                true
            }
        }),
        Box::new(move |_, cx| {
            let mut found = found;
            if !*failed.borrow() {
                let sets = sets.borrow();
                let results: Vec<CatalogResult<'_>> = ids
                    .iter()
                    .zip(sets.iter())
                    .filter_map(|(id, set)| {
                        let set = set.as_ref()?;
                        Some(CatalogResult {
                            id,
                            columns: &set.columns,
                            rows: &set.rows,
                        })
                    })
                    .collect();
                if let Ok(graphs) = engine.parse_graphs(&results) {
                    found.extend(
                        graphs
                            .into_iter()
                            .filter(|g| !g.vertex_tables.is_empty())
                            .map(|graph| GraphChoice { graph, target }),
                    );
                }
            }
            discover_from(next_context, targets, index + 1, found, cx, on_done);
        }),
    );
}

/// The picker list: one button per graph.
pub fn render_picker<V: 'static>(
    id_prefix: &'static str,
    choices: &[GraphChoice],
    cx: &mut gpui::Context<V>,
    on_pick: impl Fn(&mut V, usize, &mut gpui::Context<V>) + 'static,
) -> AnyElement {
    let s = Theme::scaled;
    let on_pick = Rc::new(on_pick);
    div()
        .flex()
        .flex_col()
        .gap(px(s(6.0)))
        .child(
            div()
                .text_color(Theme::text_dim())
                .child(crate::localization::text("graph.stats.pick_graph")),
        )
        .children(choices.iter().enumerate().map(|(i, choice)| {
            let on_pick = on_pick.clone();
            Button::new((id_prefix, i))
                .label(choice.title())
                .on_click(cx.listener(move |this, _, _, cx| on_pick(this, i, cx)))
        }))
        .into_any_element()
}

/// The Refresh button label both graph panes use.
pub(crate) fn refresh_label() -> String {
    crate::localization::text("graph.stats.refresh")
}

pub(crate) fn status_line(text: String) -> AnyElement {
    div()
        .p(px(Theme::scaled(12.0)))
        .text_color(Theme::text_dim())
        .whitespace_normal()
        .child(text)
        .into_any_element()
}

pub(crate) fn section_heading(text: String) -> AnyElement {
    div()
        .pt(px(Theme::scaled(10.0)))
        .pb(px(Theme::scaled(2.0)))
        .text_size(px(Theme::font_size_ratio(0.85)))
        .text_color(Theme::text_dim())
        .child(text)
        .into_any_element()
}

pub(crate) fn fmt_count(n: u64) -> String {
    crate::graph::plan_overlay::group_digits(
        n,
        crate::execution_plan_view::plan_number_style().group,
    )
}

fn fmt_opt(n: Option<u64>) -> String {
    n.map(fmt_count).unwrap_or_else(|| "—".to_string())
}

fn fmt_decimal(x: f64) -> String {
    let style = crate::execution_plan_view::plan_number_style();
    let text = format!("{x:.2}");
    if style.decimal == '.' {
        text
    } else {
        text.replace('.', &style.decimal.to_string())
    }
}

// ---- the pane -------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Discovering,
    Choosing,
    Ready,
}

pub struct GraphStatsPane {
    context: ToolDialogContext,
    phase: Phase,
    choices: Vec<GraphChoice>,
    selected: Option<usize>,
    queries: Vec<StatsQuery>,
    results: Vec<StatsResult>,
    stats: Option<GraphStats>,
    running: bool,
    generation: u64,
    focus_handle: FocusHandle,
    frame: DialogFrame,
    windowed: bool,
}

impl EventEmitter<ToolDialogEvent> for GraphStatsPane {}

impl GraphStatsPane {
    /// `preset` opens straight on one graph (the schema tree's context
    /// menu); `None` looks for graphs on the connection first.
    pub fn new(
        context: ToolDialogContext,
        preset: Option<GraphChoice>,
        cx: &mut gpui::Context<Self>,
    ) -> Self {
        let mut this = Self {
            context,
            phase: Phase::Discovering,
            choices: Vec::new(),
            selected: None,
            queries: Vec::new(),
            results: Vec::new(),
            stats: None,
            running: false,
            generation: 0,
            focus_handle: cx.focus_handle(),
            frame: DialogFrame::new(Theme::scaled(820.0), Theme::scaled(620.0)),
            windowed: false,
        };
        match preset {
            Some(choice) => {
                this.choices = vec![choice];
                this.pick(0, cx);
            }
            None => this.discover(cx),
        }
        this
    }

    fn discover(&mut self, cx: &mut gpui::Context<Self>) {
        self.generation += 1;
        let generation = self.generation;
        self.phase = Phase::Discovering;
        discover_graphs(&self.context, cx, move |this: &mut Self, found, cx| {
            if this.generation != generation {
                return;
            }
            this.choices = found;
            if this.choices.len() == 1 {
                this.pick(0, cx);
            } else {
                this.phase = Phase::Choosing;
            }
            cx.notify();
        });
        cx.notify();
    }

    fn pick(&mut self, index: usize, cx: &mut gpui::Context<Self>) {
        self.selected = Some(index);
        self.phase = Phase::Ready;
        self.refresh(cx);
    }

    fn choice(&self) -> Option<&GraphChoice> {
        self.choices.get(self.selected?)
    }

    fn refresh(&mut self, cx: &mut gpui::Context<Self>) {
        let Some(choice) = self.choice().cloned() else {
            return;
        };
        self.generation += 1;
        let generation = self.generation;
        self.queries = graph_engine(choice.target).stats_queries(&choice.graph);
        self.results.clear();
        self.stats = Some(aggregate_stats(&choice.graph, &[]));
        self.running = true;
        let kinds: Vec<_> = self.queries.iter().map(|q| q.kind.clone()).collect();
        let graph = choice.graph.clone();
        run_sequence(
            &self.context,
            self.queries.iter().map(|q| q.sql.clone()).collect(),
            cx,
            Rc::new(move |this: &mut Self, index, result, cx| {
                if this.generation != generation {
                    return false;
                }
                this.results.push(StatsResult {
                    kind: kinds[index].clone(),
                    outcome: result.map(|set| StatsRows {
                        columns: set.columns,
                        rows: set.rows,
                    }),
                });
                this.stats = Some(aggregate_stats(&graph, &this.results));
                cx.notify();
                true
            }),
            Box::new(move |this: &mut Self, cx| {
                if this.generation == generation {
                    this.running = false;
                    cx.notify();
                }
            }),
        );
        cx.notify();
    }

    fn open_queries(&mut self, cx: &mut gpui::Context<Self>) {
        let Some(choice) = self.choice() else {
            return;
        };
        let separator = if choice.target == GraphTarget::Native(GraphDialect::FalkorDb) {
            "\n"
        } else {
            ";\n\n"
        };
        let mut sql = stats_script(&self.queries, separator);
        if separator != "\n" && !sql.is_empty() {
            sql.push(';');
        }
        cx.emit(ToolDialogEvent::ScriptToEditorForProfile {
            sql,
            profile: Box::new(self.context.profile.clone()),
        });
    }

    fn close(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) {
        if self.windowed {
            window.remove_window();
        } else {
            cx.emit(ToolDialogEvent::Close);
        }
    }

    fn pop_out(&mut self, cx: &mut gpui::Context<Self>) {
        let entity = cx.entity();
        let connection = self.context.profile.name.clone();
        cx.defer(move |cx| {
            let build_entity = entity.clone();
            let opened = crate::dialog::open_detached(
                crate::dialog::DetachedOptions::localized_with(
                    move || {
                        crate::localization::format(
                            "graph.stats.title",
                            &[("connection", &connection)],
                        )
                    },
                    Theme::scaled(820.0),
                    Theme::scaled(660.0),
                ),
                None,
                cx,
                move |_, cx| {
                    build_entity.update(cx, |pane, _| pane.windowed = true);
                    build_entity
                },
            );
            if opened.is_some() {
                entity.update(cx, |_, cx| cx.emit(ToolDialogEvent::Close));
            }
        });
    }

    fn render_stats(&self, stats: &GraphStats) -> AnyElement {
        let s = Theme::scaled;
        let tile = |label: String, value: String| {
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w(px(s(120.0)))
                .p(px(s(8.0)))
                .border_1()
                .border_color(Theme::border())
                .rounded(px(s(6.0)))
                .child(
                    div()
                        .text_size(px(Theme::font_size_ratio(0.8)))
                        .text_color(Theme::text_dim())
                        .child(label),
                )
                .child(
                    div()
                        .text_size(px(Theme::font_size_ratio(1.3)))
                        .text_color(Theme::text())
                        .child(value),
                )
        };
        let totals = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(px(s(8.0)))
            .child(tile(
                crate::localization::text("graph.stats.total_vertices"),
                fmt_opt(stats.totals.vertices),
            ))
            .child(tile(
                crate::localization::text("graph.stats.total_edges"),
                fmt_opt(stats.totals.edges),
            ))
            .child(tile(
                crate::localization::text("graph.stats.average_degree"),
                stats
                    .totals
                    .average_degree
                    .map(fmt_decimal)
                    .unwrap_or_else(|| "—".to_string()),
            ))
            .child(tile(
                crate::localization::text("graph.stats.total_orphans"),
                fmt_opt(stats.totals.orphans),
            ));

        let insights = stats.insights.iter().map(|i| {
            div()
                .whitespace_normal()
                .text_color(Theme::warning())
                .child(insight_text(i))
        });

        let vertex_rows = stats.vertex_tables.iter().map(|v| {
            let mut detail = crate::localization::format(
                "graph.stats.vertices_count",
                &[("count", &fmt_opt(v.count))],
            );
            if let Some(o) = v.orphans {
                detail.push_str(" · ");
                detail.push_str(&crate::localization::format(
                    "graph.stats.orphans_count",
                    &[
                        ("count", &fmt_count(o)),
                        (
                            "percent",
                            &v.orphan_share()
                                .map(|p| format!("{:.0}", p * 100.0))
                                .unwrap_or_else(|| "—".to_string()),
                        ),
                    ],
                ));
            }
            table_row(element_name(&v.alias, v.label.as_deref()), detail)
        });

        let edge_blocks = stats.edge_tables.iter().map(|e| {
            let mut head = crate::localization::format(
                "graph.stats.edges_count",
                &[("count", &fmt_opt(e.count))],
            );
            if let (Some(src), Some(dst)) = (&e.source, &e.destination) {
                head = format!("{src} → {dst} · {head}");
            }
            let summary = e.degree.map(|d| {
                crate::localization::format(
                    "graph.stats.degree_summary",
                    &[
                        ("median", &fmt_count(d.median)),
                        ("p90", &fmt_count(d.p90)),
                        ("max", &fmt_count(d.max)),
                        ("mean", &fmt_decimal(d.mean)),
                    ],
                )
            });
            let max_bin = e.histogram.iter().map(|b| b.vertices).max().unwrap_or(0);
            let bars = e.histogram.iter().map(move |b| {
                let label = if b.low == b.high {
                    fmt_count(b.low)
                } else {
                    format!("{}–{}", fmt_count(b.low), fmt_count(b.high))
                };
                let frac = if max_bin == 0 {
                    0.0
                } else {
                    b.vertices as f32 / max_bin as f32
                };
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(s(6.0)))
                    .text_size(px(Theme::font_size_ratio(0.8)))
                    .child(
                        div()
                            .w(px(s(80.0)))
                            .flex_shrink_0()
                            .text_color(Theme::text_dim())
                            .child(label),
                    )
                    .child(
                        div().flex_1().h(px(s(10.0))).child(
                            div()
                                .h_full()
                                .w(relative(frac.max(if b.vertices > 0 { 0.01 } else { 0.0 })))
                                .rounded(px(s(2.0)))
                                .bg(if b.low == 0 {
                                    Theme::text_dim()
                                } else {
                                    Theme::accent()
                                }),
                        ),
                    )
                    .child(
                        div()
                            .w(px(s(70.0)))
                            .flex_shrink_0()
                            .text_color(Theme::text())
                            .child(fmt_count(b.vertices)),
                    )
            });
            div()
                .flex()
                .flex_col()
                .gap(px(s(3.0)))
                .py(px(s(6.0)))
                .border_b_1()
                .border_color(Theme::border())
                .child(table_row(element_name(&e.alias, e.label.as_deref()), head))
                .children(summary.map(|t| {
                    div()
                        .text_size(px(Theme::font_size_ratio(0.82)))
                        .text_color(Theme::text_dim())
                        .child(t)
                }))
                .children((!e.histogram.is_empty()).then(|| {
                    div()
                        .text_size(px(Theme::font_size_ratio(0.78)))
                        .text_color(Theme::text_dim())
                        .child(crate::localization::text("graph.stats.out_degree_heading"))
                }))
                .children(bars)
        });

        let hubs = stats.top_hubs.iter().map(|h| {
            table_row(
                h.key.clone(),
                crate::localization::format(
                    "graph.stats.hub_row",
                    &[("table", &h.edge_table), ("degree", &fmt_count(h.degree))],
                ),
            )
        });

        let errors = stats.errors.iter().map(|e| {
            div()
                .whitespace_normal()
                .text_size(px(Theme::font_size_ratio(0.82)))
                .text_color(Theme::error())
                .child(e.message.clone())
        });

        div()
            .flex()
            .flex_col()
            .gap(px(s(4.0)))
            .child(totals)
            .children(insights)
            .child(section_heading(crate::localization::text(
                "graph.stats.vertex_tables_heading",
            )))
            .children(vertex_rows)
            .child(section_heading(crate::localization::text(
                "graph.stats.edge_tables_heading",
            )))
            .children(edge_blocks)
            .children(
                (!stats.top_hubs.is_empty()).then(|| {
                    section_heading(crate::localization::text("graph.stats.hubs_heading"))
                }),
            )
            .children(hubs)
            .children(
                (!stats.errors.is_empty()).then(|| {
                    section_heading(crate::localization::text("graph.stats.errors_heading"))
                }),
            )
            .children(errors)
            .into_any_element()
    }
}

fn element_name(alias: &str, label: Option<&str>) -> String {
    match label {
        Some(l) if !l.eq_ignore_ascii_case(alias) => format!("{alias} ({l})"),
        _ => alias.to_string(),
    }
}

fn table_row(name: String, detail: String) -> gpui::Div {
    let s = Theme::scaled;
    div()
        .flex()
        .flex_row()
        .gap(px(s(12.0)))
        .child(
            div()
                .w(px(s(220.0)))
                .flex_shrink_0()
                .text_color(Theme::text())
                .child(name),
        )
        .child(
            div()
                .flex_1()
                .whitespace_normal()
                .text_color(Theme::text_dim())
                .child(detail),
        )
}

fn insight_text(insight: &StatsInsight) -> String {
    match insight {
        StatsInsight::EmptyVertexTable { vertex_table } => crate::localization::format(
            "graph.stats.insight_empty_vertex_table",
            &[("table", vertex_table)],
        ),
        StatsInsight::EmptyEdgeTable { edge_table } => crate::localization::format(
            "graph.stats.insight_empty_edge_table",
            &[("table", edge_table)],
        ),
        StatsInsight::HubConcentration {
            edge_table,
            key,
            percent,
        } => crate::localization::format(
            "graph.stats.insight_hub_concentration",
            &[
                ("table", edge_table),
                ("key", key),
                ("percent", &percent.to_string()),
            ],
        ),
        StatsInsight::SkewedDegrees {
            edge_table,
            max,
            mean,
        } => crate::localization::format(
            "graph.stats.insight_skewed_degrees",
            &[
                ("table", edge_table),
                ("max", &fmt_count(*max)),
                ("mean", &fmt_decimal(*mean)),
            ],
        ),
        StatsInsight::ManyOrphans {
            vertex_table,
            orphans,
            percent,
        } => crate::localization::format(
            "graph.stats.insight_many_orphans",
            &[
                ("table", vertex_table),
                ("count", &fmt_count(*orphans)),
                ("percent", &percent.to_string()),
            ],
        ),
    }
}

impl gpui::Focusable for GraphStatsPane {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for GraphStatsPane {
    fn render(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        let s = Theme::scaled;
        let body: AnyElement = match self.phase {
            Phase::Discovering => {
                status_line(crate::localization::text("graph.stats.loading_graphs"))
            }
            Phase::Choosing if self.choices.is_empty() => {
                status_line(crate::localization::text("graph.stats.no_graphs"))
            }
            Phase::Choosing => {
                render_picker("graph-stats-pick", &self.choices, cx, |this, i, cx| {
                    this.pick(i, cx)
                })
            }
            Phase::Ready => {
                let header = self.choice().map(|c| {
                    div()
                        .text_size(px(Theme::font_size_ratio(1.1)))
                        .text_color(Theme::text())
                        .child(c.title())
                });
                let progress = self.running.then(|| {
                    div()
                        .text_size(px(Theme::font_size_ratio(0.82)))
                        .text_color(Theme::text_dim())
                        .child(crate::localization::format(
                            "graph.stats.running",
                            &[
                                ("done", &self.results.len().to_string()),
                                ("total", &self.queries.len().to_string()),
                            ],
                        ))
                });
                div()
                    .flex()
                    .flex_col()
                    .gap(px(s(8.0)))
                    .children(header)
                    .children(progress)
                    .children(self.stats.as_ref().map(|st| self.render_stats(st)))
                    .into_any_element()
            }
        };
        let focus_handle = self.focus_handle.clone();
        let mut dialog = Dialog::new("graph-stats-pane", |this: &mut Self| &mut this.frame)
            .title(crate::localization::format(
                "graph.stats.title",
                &[("connection", &self.context.profile.name)],
            ))
            .easy_close(true)
            .key_context("GraphStatsPane")
            .track_focus(&focus_handle)
            .windowed(self.windowed)
            .on_close(|this, window, cx| this.close(window, cx))
            .child(body);
        if self.phase == Phase::Ready {
            dialog = dialog
                .leading_button(
                    Button::new("graph-stats-refresh")
                        .label(refresh_label())
                        .disabled(self.running)
                        .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                )
                .leading_button(
                    Button::new("graph-stats-open-queries")
                        .label(crate::localization::text("graph.stats.open_queries"))
                        .on_click(cx.listener(|this, _, _, cx| this.open_queries(cx))),
                );
            if self.choices.len() > 1 {
                dialog = dialog.leading_button(
                    Button::new("graph-stats-change")
                        .label(crate::localization::text("graph.stats.change_graph"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.generation += 1;
                            this.running = false;
                            this.phase = Phase::Choosing;
                            cx.notify();
                        })),
                );
            }
        }
        if !self.windowed {
            dialog = dialog.detachable(|this, _window, cx| this.pop_out(cx));
        }
        dialog.build(self, window, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_intel::graph::StatsKind;
    use sqlly_lang::graph::model::sample_social_graph;

    #[test]
    fn candidates_follow_the_engine() {
        assert_eq!(
            candidate_targets(DatabaseType::Postgres),
            vec![
                GraphTarget::Native(GraphDialect::PgPgq),
                GraphTarget::Native(GraphDialect::PgAge)
            ]
        );
        assert_eq!(
            candidate_targets(DatabaseType::SqlServer),
            vec![GraphTarget::Native(GraphDialect::SqlServer)]
        );
        assert_eq!(
            candidate_targets(DatabaseType::Redis),
            vec![GraphTarget::Native(GraphDialect::FalkorDb)]
        );
        assert!(candidate_targets(DatabaseType::MySql).is_empty());
    }

    #[test]
    fn choice_titles_name_the_dialect() {
        let c = GraphChoice {
            graph: sample_social_graph(),
            target: GraphTarget::Native(GraphDialect::PgAge),
        };
        assert!(c.title().starts_with("social · "), "{}", c.title());
    }

    #[test]
    fn insight_text_fills_every_placeholder() {
        for i in [
            StatsInsight::EmptyVertexTable {
                vertex_table: "person".into(),
            },
            StatsInsight::EmptyEdgeTable {
                edge_table: "knows".into(),
            },
            StatsInsight::HubConcentration {
                edge_table: "knows".into(),
                key: "7".into(),
                percent: 53,
            },
            StatsInsight::SkewedDegrees {
                edge_table: "knows".into(),
                max: 160,
                mean: 3.9,
            },
            StatsInsight::ManyOrphans {
                vertex_table: "person".into(),
                orphans: 29,
                percent: 29,
            },
        ] {
            let text = insight_text(&i);
            assert!(!text.contains('{'), "{text}");
            assert!(!text.is_empty());
        }
    }

    #[gpui::test]
    fn preset_graph_renders_progressively(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let context = crate::tool_dialog::unreachable_tool_context(DatabaseType::Postgres);
        let choice = GraphChoice {
            graph: sample_social_graph(),
            target: GraphTarget::Native(GraphDialect::PgPgq),
        };
        let (view, cx) =
            cx.add_window_view(|_window, cx| GraphStatsPane::new(context, Some(choice), cx));
        cx.run_until_parked();
        view.update(cx, |pane, cx| {
            assert_eq!(pane.phase, Phase::Ready);
            assert!(!pane.queries.is_empty());
            // Simulate one count arriving.
            pane.results = vec![StatsResult {
                kind: StatsKind::VertexCount {
                    vertex_table: "person".into(),
                },
                outcome: Ok(StatsRows {
                    columns: vec![],
                    rows: vec![vec![sqlly_core::event::CellValue::I64(42)]],
                }),
            }];
            pane.stats = Some(aggregate_stats(&sample_social_graph(), &pane.results));
            cx.notify();
        });
        cx.run_until_parked();
        view.read_with(cx, |pane, _| {
            assert_eq!(pane.stats.as_ref().unwrap().totals.vertices, Some(42));
        });
    }
}
