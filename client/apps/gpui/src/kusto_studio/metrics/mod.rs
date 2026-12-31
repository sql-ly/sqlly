//! Metrics: what Azure Monitor recorded about the cluster, Azure Advisor's
//! recommendations, and ready-made queries over the diagnostic logs. When
//! Azure cannot be read, the page says why and links to the portal.

pub(crate) mod azure;
mod chart;

use std::collections::HashMap;
use std::future::Future;

use gpui::prelude::*;
use gpui::{AnyElement, AnyView, App, ClipboardItem, Context, Entity, Render, Window, div, px};
use gpui_component::button::Button;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::{Disableable as _, Sizable as _};
use sqlly_kusto::metrics::{
    AdviceList, Aggregation, Cloud, ClusterResource, Concern, Home, LogQuery, METRICS, Metric,
    MetricGroup, Series, Unit, Window as Span, Workspace, log_query,
};

use self::azure::Problem;
use super::StudioContext;
use super::activity::shared::{choices, dim, heading, notice, row};
use super::kit;
use crate::localization;
use crate::theme::Theme;

pub fn build(ctx: StudioContext, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| MetricsView::new(ctx, window, cx)).into()
}

struct MetricsView {
    ctx: StudioContext,
    home: Home,
    span: Span,
    cluster: Option<ClusterResource>,
    /// Why the cluster's resource or a token could not be had.
    problem: Option<Problem>,
    /// By the metric's name in Azure Monitor.
    series: HashMap<String, Series>,
    /// Requests that failed; the metrics of the others still show.
    refused: Vec<Problem>,
    waiting: Vec<Aggregation>,
    advice: Option<Result<AdviceList, Problem>>,
    locating: bool,
    /// Answers to an older request are dropped.
    generation: usize,
    workspace_input: Entity<InputState>,
    workspace: String,
}

impl MetricsView {
    fn new(ctx: StudioContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let workspace_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(localization::input_placeholder(
                window,
                cx,
                "kusto_studio.metrics.workspace_placeholder",
            ))
        });
        cx.subscribe_in(
            &workspace_input,
            window,
            |this: &mut Self, input, event: &InputEvent, _, cx| {
                if let InputEvent::Change = event {
                    this.workspace = input.read(cx).value().to_string();
                    cx.notify();
                }
            },
        )
        .detach();
        let home = Home::of(&ctx.profile.server);
        let mut this = Self {
            ctx,
            home,
            span: Span::Day,
            cluster: None,
            problem: None,
            series: HashMap::new(),
            refused: Vec::new(),
            waiting: Vec::new(),
            advice: None,
            locating: false,
            generation: 0,
            workspace_input,
            workspace: String::new(),
        };
        this.load(cx);
        this
    }

    /// Run `work` off the UI thread; its answer is dropped when a newer load
    /// has begun.
    fn run<T: Send + 'static>(
        &self,
        cx: &mut Context<Self>,
        work: impl Future<Output = Result<T, Problem>> + Send + 'static,
        done: impl FnOnce(&mut Self, Result<T, Problem>, &mut Context<Self>) + 'static,
    ) {
        let generation = self.generation;
        let task = crate::tokio_handle().spawn(work);
        cx.spawn(async move |this, cx| {
            let result = task
                .await
                .unwrap_or_else(|e| Err(Problem::Failed(e.to_string())));
            let _ = this.update(cx, |this, cx| {
                if this.generation == generation {
                    done(this, result, cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        // SQLLY signs in through the public cloud's directory, whose tokens
        // the other clouds do not take. Nothing is sent for them.
        if self.home != Home::Azure(Cloud::Public) {
            return;
        }
        let cloud = Cloud::Public;
        self.generation += 1;
        self.locating = true;
        self.problem = None;
        self.series.clear();
        self.refused.clear();
        self.waiting.clear();
        self.advice = None;
        let profile = self.ctx.profile.clone();
        let known = self.cluster.clone();
        let find = async move {
            let transport = azure::transport()?;
            let token = azure::token(&profile, transport.clone()).await?;
            let cluster = match known {
                Some(cluster) => cluster,
                None => azure::locate(&transport, cloud, &profile.server, &token).await?,
            };
            Ok::<_, Problem>((transport, token, cluster))
        };
        self.run(cx, find, move |this, result, cx| {
            this.locating = false;
            let (transport, token, cluster) = match result {
                Ok(found) => found,
                Err(problem) => {
                    this.problem = Some(problem);
                    return;
                }
            };
            this.cluster = Some(cluster.clone());
            let span = this.span;
            this.waiting = Aggregation::ALL.to_vec();
            for aggregation in Aggregation::ALL {
                let (transport, token, cluster) =
                    (transport.clone(), token.clone(), cluster.clone());
                let read = async move {
                    azure::metrics(&transport, cloud, &cluster, aggregation, span, &token).await
                };
                this.run(cx, read, move |this, result, _| {
                    this.waiting.retain(|a| *a != aggregation);
                    match result {
                        Ok(series) => this
                            .series
                            .extend(series.into_iter().map(|s| (s.id.clone(), s))),
                        Err(problem) => this.refused.push(problem),
                    }
                });
            }
            let read = async move { azure::advice(&transport, cloud, &cluster, &token).await };
            this.run(cx, read, |this, result, _| this.advice = Some(result));
        });
        cx.notify();
    }

    fn set_span(&mut self, span: Span, cx: &mut Context<Self>) {
        self.span = span;
        self.load(cx);
    }

    /// The best portal page there is: the cluster's own, else the list.
    fn portal_button(&self, id: &'static str, cloud: Cloud, page: &'static str) -> Button {
        let (label, url) = match &self.cluster {
            Some(cluster) => (
                localization::text("kusto_studio.metrics.portal_cluster_button"),
                cluster.portal_page(cloud, page),
            ),
            None => (
                localization::text("kusto_studio.metrics.portal_list_button"),
                cloud.clusters_page(),
            ),
        };
        let ctx = self.ctx.clone();
        Button::new(id)
            .xsmall()
            .outline()
            .label(label)
            .on_click(move |_, _, cx| ctx.open_url(url.clone(), cx))
    }

    fn concerns(&self) -> Vec<(Metric, Concern)> {
        METRICS
            .into_iter()
            .filter_map(|metric| {
                let series = self.series.get(metric.id())?;
                Some((metric, metric.concern(series)?))
            })
            .collect()
    }

    fn azure_blocks(&self, cloud: Cloud) -> Vec<AnyElement> {
        let mut out = Vec::new();
        if let Some(problem) = &self.problem {
            out.push(
                notice(Theme::warning())
                    .child(problem_text(problem))
                    .child(row().child(self.portal_button(
                        "kusto-metrics-portal",
                        cloud,
                        "metrics",
                    )))
                    .into_any_element(),
            );
            return out;
        }
        if self.locating {
            out.push(dim(localization::text("kusto_studio.metrics.locating")).into_any_element());
            return out;
        }
        for (metric, concern) in self.concerns() {
            out.push(
                notice(Theme::warning())
                    .child(heading(metric_label(metric)))
                    .child(dim(concern_text(concern)))
                    .into_any_element(),
            );
        }
        // The four requests are refused for the same reason or not at all,
        // so one of each reason is enough.
        let mut told: Vec<&Problem> = Vec::new();
        for problem in &self.refused {
            if !told.contains(&problem) {
                told.push(problem);
                out.push(
                    notice(Theme::warning())
                        .child(problem_text(problem))
                        .into_any_element(),
                );
            }
        }
        out.extend(MetricGroup::ALL.map(|group| self.group(group)));
        out
    }

    fn group(&self, group: MetricGroup) -> AnyElement {
        let s = Theme::scaled;
        let title = localization::text(match group {
            MetricGroup::Cluster => "kusto_studio.metrics.cluster_heading",
            MetricGroup::Queries => "kusto_studio.metrics.queries_heading",
            MetricGroup::Ingestion => "kusto_studio.metrics.ingestion_heading",
            MetricGroup::Streaming => "kusto_studio.metrics.streaming_heading",
            MetricGroup::Views => "kusto_studio.metrics.views_heading",
        });
        let tiles = METRICS
            .into_iter()
            .filter(|metric| metric.group() == group)
            .map(|metric| self.tile(metric));
        div()
            .flex()
            .flex_col()
            .gap(px(s(8.0)))
            .child(heading(title))
            .child(kit::card_row().children(tiles))
            .into_any_element()
    }

    fn tile(&self, metric: Metric) -> AnyElement {
        let s = Theme::scaled;
        let small = |text: String| dim(text).text_size(px(Theme::font_size_ratio(0.85)));
        let series = self.series.get(metric.id());
        let latest = series.and_then(Series::latest);
        let highest = series.and_then(Series::maximum);
        let waiting = self.waiting.contains(&metric.aggregation());
        let value = match latest {
            Some(value) => amount(metric.unit(), value),
            None if waiting => localization::text("kusto_studio.metrics.tile_loading"),
            None => localization::text("kusto_studio.metrics.no_data"),
        };
        let note = match (series.and_then(|s| s.error.clone()), highest) {
            (Some(error), _) => Some(error),
            (None, Some(highest)) => Some(localization::format(
                "kusto_studio.metrics.highest_line",
                &[("value", amount(metric.unit(), highest))],
            )),
            (None, None) => None,
        };
        let concern = series.and_then(|series| metric.concern(series));
        let color = if concern.is_some() {
            Theme::warning()
        } else {
            Theme::accent()
        };
        // Percentages share one scale, so a calm CPU looks calm.
        let top = match metric.unit() {
            Unit::Percent => highest.unwrap_or(0.0).max(100.0),
            _ => highest.unwrap_or(0.0),
        };
        let plot = series
            .filter(|_| latest.is_some())
            .map(|series| chart::line(&series.points, top, color));
        div()
            .w(px(s(250.0)))
            .p(px(s(10.0)))
            .rounded(px(s(6.0)))
            .border_1()
            .border_color(if concern.is_some() {
                Theme::warning()
            } else {
                Theme::border()
            })
            .flex()
            .flex_col()
            .gap(px(s(4.0)))
            .child(small(metric_label(metric)))
            .child(
                row()
                    .child(
                        div()
                            .text_size(px(Theme::font_size_ratio(1.3)))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(value),
                    )
                    .child(small(reading(metric.aggregation()))),
            )
            .child(div().h(px(s(56.0))).children(plot))
            .children(note.map(small))
            .into_any_element()
    }

    fn advice_block(&self, cloud: Cloud) -> AnyElement {
        let s = Theme::scaled;
        let body = match &self.advice {
            None if self.problem.is_some() => {
                dim(localization::text("kusto_studio.metrics.advice_unread")).into_any_element()
            }
            None => kit::loading(),
            Some(Err(problem)) => div().child(problem_text(problem)).into_any_element(),
            Some(Ok(list)) => {
                let empty = list.items.is_empty().then(|| {
                    dim(localization::text(if list.partial {
                        "kusto_studio.metrics.advice_empty_in_part"
                    } else {
                        "kusto_studio.metrics.advice_empty"
                    }))
                });
                let partial = (list.partial && !list.items.is_empty())
                    .then(|| dim(localization::text("kusto_studio.metrics.advice_partial")));
                let items = list.items.iter().enumerate().map(|(i, advice)| {
                    let missing = || localization::text("kusto_studio.metrics.advice_missing");
                    let facts = localization::format(
                        "kusto_studio.metrics.advice_facts",
                        &[
                            ("category", advice.category.clone().unwrap_or_else(missing)),
                            ("impact", advice.impact.clone().unwrap_or_else(missing)),
                        ],
                    );
                    let database = advice.database.as_ref().map(|name| {
                        dim(localization::format(
                            "kusto_studio.metrics.advice_database",
                            &[("database_name", name)],
                        ))
                    });
                    let link = advice.learn_more.clone().map(|url| {
                        let ctx = self.ctx.clone();
                        Button::new(("kusto-advice-link", i))
                            .xsmall()
                            .outline()
                            .label(localization::text("kusto_studio.metrics.advice_link"))
                            .on_click(move |_, _, cx| ctx.open_url(url.clone(), cx))
                    });
                    notice(Theme::border())
                        .child(heading(advice.problem.clone().unwrap_or_else(missing)))
                        .children(
                            advice
                                .solution
                                .clone()
                                .filter(|solution| Some(solution) != advice.problem.as_ref())
                                .map(|solution| div().child(solution)),
                        )
                        .child(row().child(dim(facts)).children(database).children(link))
                });
                div()
                    .flex()
                    .flex_col()
                    .gap(px(s(8.0)))
                    .children(empty)
                    .children(partial)
                    .children(items)
                    .into_any_element()
            }
        };
        div()
            .flex()
            .flex_col()
            .gap(px(s(6.0)))
            .child(
                row()
                    .child(heading(localization::text(
                        "kusto_studio.metrics.advice_heading",
                    )))
                    .child(self.portal_button("kusto-advice-portal", cloud, "overview")),
            )
            .child(body)
            .into_any_element()
    }

    fn logs_block(&self, cloud: Cloud) -> AnyElement {
        let s = Theme::scaled;
        // Only the public cloud's workspaces have a documented address that
        // a cluster can query.
        let reachable = cloud == Cloud::Public;
        let workspace = reachable
            .then(|| Workspace::parse(&self.workspace))
            .flatten();
        let wrong = reachable && workspace.is_none() && !self.workspace.trim().is_empty();
        let queries = LogQuery::ALL.into_iter().enumerate().map(|(i, query)| {
            let kql = log_query(query, workspace.as_ref(), self.cluster.as_ref());
            let title = log_label(query);
            let (ctx, open_title, open_kql) = (self.ctx.clone(), title.clone(), kql.clone());
            row()
                .child(div().w(px(s(320.0))).child(title))
                .child(
                    div()
                        .w(px(s(170.0)))
                        .font_family(Theme::editor_font_family())
                        .text_color(Theme::text_dim())
                        .child(query.table()),
                )
                .child(
                    Button::new(("kusto-log-copy", i))
                        .xsmall()
                        .outline()
                        .label(localization::text("kusto_studio.metrics.log_copy_button"))
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(kql.clone()));
                        }),
                )
                .children(workspace.is_some().then(|| {
                    Button::new(("kusto-log-open", i))
                        .xsmall()
                        .outline()
                        .label(localization::text("kusto_studio.metrics.log_open_button"))
                        .on_click(move |_, _, cx| {
                            ctx.open_kql(open_title.clone(), open_kql.clone(), cx);
                        })
                }))
        });
        div()
            .flex()
            .flex_col()
            .gap(px(s(6.0)))
            .child(heading(localization::text(
                "kusto_studio.metrics.logs_heading",
            )))
            .child(dim(localization::text("kusto_studio.metrics.logs_note")))
            .when(reachable, |d| {
                d.child(dim(localization::text(
                    "kusto_studio.metrics.workspace_label",
                )))
                .child(Input::new(&self.workspace_input).small())
            })
            .children(wrong.then(|| {
                div()
                    .text_color(Theme::warning())
                    .child(localization::text("kusto_studio.metrics.workspace_wrong"))
            }))
            .children(queries)
            .into_any_element()
    }
}

fn problem_text(problem: &Problem) -> AnyElement {
    let (text, server) = match problem {
        Problem::NoAccount => (
            localization::text("kusto_studio.metrics.problem_no_account"),
            None,
        ),
        Problem::SignInAgain => (
            localization::text("kusto_studio.metrics.problem_sign_in"),
            None,
        ),
        Problem::Denied(message) => (
            localization::text("kusto_studio.metrics.problem_denied"),
            Some(message),
        ),
        Problem::NotFound { searched, unread } => (
            if *unread > 0 {
                localization::format(
                    "kusto_studio.metrics.problem_not_found_in_part",
                    &[
                        ("searched", localization::count(*searched)),
                        ("unread", localization::count(*unread)),
                    ],
                )
            } else {
                localization::format(
                    "kusto_studio.metrics.problem_not_found",
                    &[("searched", localization::count(*searched))],
                )
            },
            None,
        ),
        Problem::Failed(message) => (
            localization::text("kusto_studio.metrics.problem_failed"),
            Some(message),
        ),
    };
    div()
        .flex()
        .flex_col()
        .child(text)
        .children(server.filter(|m| !m.trim().is_empty()).map(|message| {
            div()
                .font_family(Theme::editor_font_family())
                .text_size(px(Theme::font_size_ratio(0.85)))
                .text_color(Theme::text_dim())
                .child(message.clone())
        }))
        .into_any_element()
}

fn amount(unit: Unit, value: f64) -> String {
    let decimals = if value.abs() >= 100.0 || value.fract() == 0.0 {
        0
    } else {
        1
    };
    let number = localization::decimal(value, decimals);
    match unit {
        Unit::Count => number,
        Unit::Bytes => crate::number_format::short_bytes_f64(value),
        Unit::Percent => {
            localization::format("kusto_studio.metrics.percent_value", &[("value", number)])
        }
        Unit::Seconds => {
            localization::format("kusto_studio.metrics.seconds_value", &[("value", number)])
        }
        Unit::Milliseconds => localization::format(
            "kusto_studio.metrics.milliseconds_value",
            &[("value", number)],
        ),
        Unit::Minutes => {
            localization::format("kusto_studio.metrics.minutes_value", &[("value", number)])
        }
    }
}

/// How each point sums up its slice of time.
fn reading(aggregation: Aggregation) -> String {
    localization::text(match aggregation {
        Aggregation::Average => "kusto_studio.metrics.reading_average",
        Aggregation::Maximum => "kusto_studio.metrics.reading_maximum",
        Aggregation::Total => "kusto_studio.metrics.reading_total",
        Aggregation::Count => "kusto_studio.metrics.reading_count",
    })
}

fn metric_label(metric: Metric) -> String {
    localization::text(match metric {
        Metric::Cpu => "kusto_studio.metrics.cpu_tile",
        Metric::CacheUtilizationFactor => "kusto_studio.metrics.cache_tile",
        Metric::KeepAlive => "kusto_studio.metrics.keep_alive_tile",
        Metric::InstanceCount => "kusto_studio.metrics.instances_tile",
        Metric::FollowerLatency => "kusto_studio.metrics.follower_tile",
        Metric::ThrottledCommands => "kusto_studio.metrics.throttled_commands_tile",
        Metric::Extents => "kusto_studio.metrics.extents_tile",
        Metric::QueryDuration => "kusto_studio.metrics.query_duration_tile",
        Metric::QueryResult => "kusto_studio.metrics.query_count_tile",
        Metric::ConcurrentQueries => "kusto_studio.metrics.concurrent_tile",
        Metric::ThrottledQueries => "kusto_studio.metrics.throttled_queries_tile",
        Metric::IngestionLatency => "kusto_studio.metrics.ingestion_latency_tile",
        Metric::IngestionVolume => "kusto_studio.metrics.ingestion_volume_tile",
        Metric::IngestionUtilization => "kusto_studio.metrics.ingestion_utilization_tile",
        Metric::IngestionResult => "kusto_studio.metrics.ingestion_result_tile",
        Metric::BatchDuration => "kusto_studio.metrics.batch_duration_tile",
        Metric::BatchSize => "kusto_studio.metrics.batch_size_tile",
        Metric::BatchesProcessed => "kusto_studio.metrics.batches_tile",
        Metric::StreamingDataRate => "kusto_studio.metrics.streaming_rate_tile",
        Metric::StreamingDuration => "kusto_studio.metrics.streaming_duration_tile",
        Metric::StreamingResults => "kusto_studio.metrics.streaming_requests_tile",
        Metric::StreamingUtilization => "kusto_studio.metrics.streaming_utilization_tile",
        Metric::ViewAge => "kusto_studio.metrics.view_age_tile",
        Metric::ViewHealth => "kusto_studio.metrics.view_health_tile",
        Metric::ViewDataLoss => "kusto_studio.metrics.view_loss_tile",
        Metric::ExportLateness => "kusto_studio.metrics.export_lateness_tile",
        Metric::ExportPending => "kusto_studio.metrics.export_pending_tile",
        Metric::PartitioningPercentage => "kusto_studio.metrics.partitioning_tile",
    })
}

fn concern_text(concern: Concern) -> String {
    localization::text(match concern {
        Concern::HotDataDoesNotFit => "kusto_studio.metrics.concern_cache",
        Concern::NotResponding => "kusto_studio.metrics.concern_keep_alive",
        Concern::Throttled => "kusto_studio.metrics.concern_throttled",
        Concern::ViewsUnhealthy => "kusto_studio.metrics.concern_views",
        Concern::ViewDataLoss => "kusto_studio.metrics.concern_view_loss",
    })
}

fn log_label(query: LogQuery) -> String {
    localization::text(match query {
        LogQuery::SlowQueries => "kusto_studio.metrics.log_slow_queries",
        LogQuery::FailedQueries => "kusto_studio.metrics.log_failed_queries",
        LogQuery::CpuByUser => "kusto_studio.metrics.log_cpu_by_user",
        LogQuery::HeavyCommands => "kusto_studio.metrics.log_heavy_commands",
        LogQuery::IngestionFailures => "kusto_studio.metrics.log_ingestion_failures",
        LogQuery::BatchSealing => "kusto_studio.metrics.log_batch_sealing",
        LogQuery::RecentChanges => "kusto_studio.metrics.log_recent_changes",
    })
}

impl Render for MetricsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page = kit::page(
            "kusto-metrics",
            localization::text("kusto_studio.metrics.title"),
            localization::text("kusto_studio.metrics.summary"),
        );
        let cloud = match self.home {
            Home::Azure(cloud) => cloud,
            Home::Fabric => {
                return page.child(dim(localization::text("kusto_studio.metrics.fabric_note")));
            }
            Home::None => {
                return page.child(dim(localization::text("kusto_studio.metrics.local_note")));
            }
        };
        if cloud != Cloud::Public {
            return page
                .child(
                    notice(Theme::border())
                        .child(localization::text("kusto_studio.metrics.other_cloud_note"))
                        .child(row().child(self.portal_button(
                            "kusto-metrics-portal",
                            cloud,
                            "metrics",
                        ))),
                )
                .child(self.logs_block(cloud));
        }
        let spans = Span::ALL.map(|span| {
            let label = localization::text(match span {
                Span::Hour => "kusto_studio.metrics.range_hour",
                Span::SixHours => "kusto_studio.metrics.range_six_hours",
                Span::Day => "kusto_studio.metrics.range_day",
                Span::Week => "kusto_studio.metrics.range_week",
            });
            (span, label)
        });
        let busy = self.locating || !self.waiting.is_empty();
        page.child(
            row()
                .child(choices(
                    "kusto-metrics-range",
                    spans,
                    self.span,
                    cx,
                    Self::set_span,
                ))
                .child(
                    Button::new("kusto-metrics-refresh")
                        .small()
                        .outline()
                        .disabled(busy)
                        .label(localization::text("kusto_studio.metrics.refresh_button"))
                        .on_click(cx.listener(|this, _, _, cx| this.load(cx))),
                )
                .children(
                    self.cluster
                        .is_some()
                        .then(|| self.portal_button("kusto-metrics-portal-top", cloud, "metrics")),
                ),
        )
        .children(self.azure_blocks(cloud))
        .child(self.advice_block(cloud))
        .child(self.logs_block(cloud))
    }
}
