//! Health: the cluster's own verdict, each finding in plain words, capacity,
//! nodes, version and materialized views. Every read stands alone, so what
//! one role may not see never hides the rest, and what could not be read is
//! named instead of counted as fine.

use gpui::prelude::*;
use gpui::{AnyElement, AnyView, App, Context, Entity, Hsla, Render, Window, div, px, relative};
use gpui_component::button::Button;
use gpui_component::{Disableable as _, Sizable as _};
use sqlly_datatable::SqllyDataTable;
use sqlly_kusto::RawTable;
use sqlly_kusto::capacity::{self, CapacityRow, Headroom, SHOW_CAPACITY};
use sqlly_kusto::health::{
    self, Diagnostics, Finding, SHOW_DIAGNOSTICS, SHOW_NODES, SHOW_VERSION, SHOW_VIEWS, Severity,
    Verdict, ViewHealth,
};

use super::StudioContext;
use super::activity::shared::{ReadPane, dim, heading, load_error, notice, row, settle, utc};
use super::kit::{self, CancelOnDrop, Load};
use crate::localization;
use crate::theme::Theme;

pub fn build(ctx: StudioContext, _: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| HealthView::new(ctx, cx)).into()
}

/// The reads findings come from.
#[derive(Default)]
struct Checks {
    /// `Ready(None)` when the command returned no row.
    diagnostics: Load<Option<Diagnostics>>,
    capacity: Load<Vec<CapacityRow>>,
    views: Load<Vec<ViewHealth>>,
}

impl Checks {
    fn findings(&self) -> Vec<Finding> {
        let mut out = Vec::new();
        if let Some(Some(diagnostics)) = self.diagnostics.ready() {
            out.extend(diagnostics.findings());
        }
        if let Some(rows) = self.capacity.ready() {
            out.extend(health::capacity_findings(rows));
        }
        if let Some(views) = self.views.ready() {
            out.extend(health::view_findings(views));
        }
        out.sort_by_key(Finding::severity);
        out
    }

    /// The checks that gave no answer, by name.
    fn unread(&self) -> Vec<String> {
        let mut out = Vec::new();
        // An answer that leaves the question open is no answer either.
        let diagnosed = match &self.diagnostics {
            Load::Error(_) | Load::Ready(None) => false,
            Load::Ready(Some(diagnostics)) => diagnostics.is_healthy.is_some(),
            _ => true,
        };
        if !diagnosed {
            out.push(localization::text("kusto_studio.health.check_diagnostics"));
        }
        if matches!(self.capacity, Load::Error(_))
            || self.capacity.ready().is_some_and(Vec::is_empty)
        {
            out.push(localization::text("kusto_studio.health.check_capacity"));
        }
        if matches!(self.views, Load::Error(_)) {
            out.push(localization::text("kusto_studio.health.check_views"));
        }
        out
    }

    fn waiting(&self) -> bool {
        self.diagnostics.is_loading() || self.capacity.is_loading() || self.views.is_loading()
    }
}

struct HealthView {
    ctx: StudioContext,
    checks: Checks,
    version: Load<Option<String>>,
    /// Every value `.show diagnostics` reported.
    all_values: Option<Entity<SqllyDataTable>>,
    nodes: Entity<ReadPane>,
    running: [Option<CancelOnDrop>; 4],
}

impl HealthView {
    fn new(ctx: StudioContext, cx: &mut Context<Self>) -> Self {
        let nodes = cx.new(|cx| {
            ReadPane::new(
                ctx.clone(),
                "kusto-health-nodes",
                localization::text("kusto_studio.health.nodes_title"),
                localization::text("kusto_studio.health.nodes_empty"),
                SHOW_NODES.to_string(),
                cx,
            )
            .with_height(200.0)
        });
        let mut this = Self {
            ctx,
            checks: Checks::default(),
            version: Load::Idle,
            all_values: None,
            nodes,
            running: [None, None, None, None],
        };
        this.refresh(cx);
        this
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.checks.diagnostics = Load::Loading;
        self.checks.capacity = Load::Loading;
        self.checks.views = Load::Loading;
        self.version = Load::Loading;
        self.all_values = None;
        let ctx = self.ctx.clone();
        let diagnostics = kit::run_read(&ctx, SHOW_DIAGNOSTICS, cx, |this, result, cx| {
            this.checks.diagnostics = match result {
                Ok(table) => {
                    this.show_all_values(&table, cx);
                    Load::Ready(health::parse_diagnostics(&table))
                }
                Err(error) => Load::Error(settle(&this.ctx, error)),
            };
        });
        let capacity = kit::run_read(&ctx, SHOW_CAPACITY, cx, |this, result, _| {
            this.checks.capacity = match result {
                Ok(table) => Load::Ready(capacity::parse(&table)),
                Err(error) => Load::Error(settle(&this.ctx, error)),
            };
        });
        let views = kit::run_read(&ctx, SHOW_VIEWS, cx, |this, result, _| {
            this.checks.views = match result {
                Ok(table) => Load::Ready(health::parse_views(&table)),
                Err(error) => Load::Error(settle(&this.ctx, error)),
            };
        });
        let version = kit::run_read(&ctx, SHOW_VERSION, cx, |this, result, _| {
            this.version = match result {
                Ok(table) => Load::Ready(
                    table
                        .text(0, &["ProductVersion"])
                        .or_else(|| table.text(0, &["BuildVersion"])),
                ),
                Err(error) => Load::Error(settle(&this.ctx, error)),
            };
        });
        self.running = [
            Some(diagnostics),
            Some(capacity),
            Some(views),
            Some(version),
        ];
        cx.notify();
    }

    fn show_all_values(&mut self, table: &RawTable, cx: &mut Context<Self>) {
        if table.rows.is_empty() {
            return;
        }
        let flat = health::properties(
            table,
            &localization::text("kusto_studio.health.property_column"),
            &localization::text("kusto_studio.health.value_column"),
        );
        self.all_values = kit::grid(&flat, cx);
    }

    fn verdict(&self) -> AnyElement {
        let diagnostics = match &self.checks.diagnostics {
            Load::Idle | Load::Loading => return kit::loading(),
            Load::Ready(Some(diagnostics)) => Some(diagnostics),
            Load::Ready(None) | Load::Error(_) => None,
        };
        let verdict = diagnostics.map_or(Verdict::Unknown, Diagnostics::verdict);
        let (color, title, detail) = match verdict {
            Verdict::Unhealthy => (
                Theme::error(),
                localization::text("kusto_studio.health.unhealthy_title"),
                localization::text("kusto_studio.health.unhealthy_detail"),
            ),
            Verdict::AttentionRequired => (
                Theme::warning(),
                localization::text("kusto_studio.health.attention_title"),
                localization::text("kusto_studio.health.attention_detail"),
            ),
            Verdict::Healthy => (
                Theme::success(),
                localization::text("kusto_studio.health.healthy_title"),
                localization::text("kusto_studio.health.healthy_detail"),
            ),
            Verdict::AttentionUnknown => (
                Theme::text_dim(),
                localization::text("kusto_studio.health.attention_unknown_title"),
                localization::text("kusto_studio.health.attention_unknown_detail"),
            ),
            Verdict::Unknown => (
                Theme::text_dim(),
                localization::text("kusto_studio.health.unknown_title"),
                localization::text("kusto_studio.health.unknown_detail"),
            ),
        };
        notice(color)
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(1.3)))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(color)
                    .child(title),
            )
            .child(dim(detail))
            .children(load_error(&self.checks.diagnostics))
            .into_any_element()
    }

    fn facts(&self) -> AnyElement {
        let not_reported = || localization::text("kusto_studio.health.not_reported");
        let diagnostics = self.checks.diagnostics.ready().and_then(Option::as_ref);
        let scale_out = match diagnostics.and_then(|d| d.is_scale_out_required) {
            Some(true) => localization::text("kusto_studio.health.scale_out_yes"),
            Some(false) => localization::text("kusto_studio.health.scale_out_no"),
            None => not_reported(),
        };
        let nodes = diagnostics
            .and_then(|d| d.machines_total)
            .map_or_else(not_reported, localization::count);
        let offline = diagnostics.and_then(|d| d.machines_offline).map(|count| {
            localization::format(
                "kusto_studio.health.offline_note",
                &[("count", localization::count(count))],
            )
        });
        let restarted = diagnostics
            .and_then(|d| d.node_last_restarted)
            .map_or_else(not_reported, utc);
        let version = self
            .version
            .ready()
            .cloned()
            .flatten()
            .or_else(|| diagnostics.and_then(|d| d.product_version.clone()))
            .unwrap_or_else(not_reported);
        kit::card_row()
            .child(kit::card(
                localization::text("kusto_studio.health.scale_out_card"),
                scale_out,
                None,
                None,
            ))
            .child(kit::card(
                localization::text("kusto_studio.health.nodes_card"),
                nodes,
                offline,
                None,
            ))
            .child(kit::card(
                localization::text("kusto_studio.health.restart_card"),
                restarted,
                None,
                None,
            ))
            .child(kit::card(
                localization::text("kusto_studio.health.version_card"),
                version,
                None,
                None,
            ))
            .into_any_element()
    }

    fn findings_block(&self) -> AnyElement {
        let s = Theme::scaled;
        let findings = self.checks.findings();
        let unread = self.checks.unread();
        let waiting = self.checks.waiting();
        let mut out = div()
            .flex()
            .flex_col()
            .gap(px(s(8.0)))
            .child(heading(localization::text(
                "kusto_studio.health.findings_title",
            )));
        if findings.is_empty() && !waiting {
            out = out.child(dim(if unread.is_empty() {
                localization::text("kusto_studio.health.no_findings")
            } else {
                localization::text("kusto_studio.health.no_findings_in_part")
            }));
        }
        for finding in &findings {
            let (title, meaning, reason) = words(finding);
            out =
                out.child(
                    notice(severity_color(finding.severity()))
                        .child(heading(title))
                        .children(reason.map(|reason| {
                            div().font_family(Theme::editor_font_family()).child(reason)
                        }))
                        .child(dim(meaning)),
                );
        }
        if waiting {
            out = out.child(kit::loading());
        }
        if !unread.is_empty() {
            out = out.child(dim(localization::format(
                "kusto_studio.health.unread_line",
                &[("checks", unread.join(", "))],
            )));
        }
        // The others show their error in their own block.
        out = out.children(load_error(&self.checks.views));
        out.into_any_element()
    }

    fn capacity_block(&self) -> AnyElement {
        let s = Theme::scaled;
        let body = match &self.checks.capacity {
            Load::Error(error) => kit::error_block(error),
            Load::Ready(rows) if rows.is_empty() => {
                dim(localization::text("kusto_studio.health.capacity_empty")).into_any_element()
            }
            Load::Ready(rows) => div()
                .flex()
                .flex_col()
                .gap(px(s(4.0)))
                .children(rows.iter().map(capacity_row))
                .into_any_element(),
            Load::Idle | Load::Loading => kit::loading(),
        };
        div()
            .flex()
            .flex_col()
            .gap(px(s(6.0)))
            .child(heading(localization::text(
                "kusto_studio.health.capacity_title",
            )))
            .child(dim(localization::text("kusto_studio.health.capacity_note")))
            .child(body)
            .into_any_element()
    }
}

fn severity_color(severity: Severity) -> Hsla {
    match severity {
        Severity::Critical => Theme::error(),
        Severity::Warning => Theme::warning(),
        Severity::Info => Theme::border(),
    }
}

/// How many slots of one operation are taken, as a bar and in words.
fn capacity_row(row: &CapacityRow) -> impl IntoElement + use<> {
    let s = Theme::scaled;
    let headroom = row.headroom();
    let color = match headroom {
        Headroom::Full => Theme::error(),
        Headroom::Tight => Theme::warning(),
        Headroom::Free | Headroom::NoSlots | Headroom::Unknown => Theme::accent(),
    };
    let number = |value: Option<i64>| {
        value.map_or_else(
            || localization::text("kusto_studio.health.capacity_not_reported"),
            localization::count,
        )
    };
    let words = match headroom {
        Headroom::NoSlots => localization::text("kusto_studio.health.capacity_no_slots"),
        _ => localization::format(
            "kusto_studio.health.capacity_line",
            &[
                ("used", number(row.consumed)),
                ("total", number(row.total)),
                ("remaining", number(row.left())),
            ],
        ),
    };
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(s(8.0)))
        .child(
            div()
                .w(px(s(220.0)))
                .flex_none()
                .truncate()
                .child(row.resource.clone()),
        )
        .child(
            div()
                .w(px(s(160.0)))
                .flex_none()
                .h(px(s(8.0)))
                .rounded(px(s(4.0)))
                .bg(Theme::text_dim().opacity(0.16))
                .children(row.used_fraction().map(|used| {
                    div()
                        .h_full()
                        .w(relative(used as f32))
                        .rounded(px(s(4.0)))
                        .bg(color)
                })),
        )
        .child(div().child(words))
        .children(row.origin.clone().map(dim))
}

/// A finding's title, what it means and what to do, and the cluster's own
/// words for it.
fn words(finding: &Finding) -> (String, String, Option<String>) {
    let count = |n: i64| localization::count(n);
    match finding {
        Finding::NotHealthy { reason } => (
            localization::text("kusto_studio.health.not_healthy_finding"),
            localization::text("kusto_studio.health.not_healthy_meaning"),
            Some(reason.clone().unwrap_or_else(|| {
                localization::text("kusto_studio.health.not_healthy_no_reason")
            })),
        ),
        Finding::AttentionRequired { reason } => {
            (
                localization::text("kusto_studio.health.attention_finding"),
                localization::text("kusto_studio.health.attention_meaning"),
                Some(reason.clone().unwrap_or_else(|| {
                    localization::text("kusto_studio.health.attention_no_reason")
                })),
            )
        }
        Finding::MachinesOffline { offline, total } => (
            match total {
                Some(total) => localization::format(
                    "kusto_studio.health.offline_finding",
                    &[("offline", count(*offline)), ("total", count(*total))],
                ),
                None => localization::format(
                    "kusto_studio.health.offline_of_unknown_finding",
                    &[("offline", count(*offline))],
                ),
            },
            localization::text("kusto_studio.health.offline_meaning"),
            None,
        ),
        Finding::MachinesSuspended { count: n } => (
            localization::format(
                "kusto_studio.health.suspended_finding",
                &[("count", count(*n))],
            ),
            localization::text("kusto_studio.health.suspended_meaning"),
            None,
        ),
        Finding::RowStoreUnhealthy => (
            localization::text("kusto_studio.health.row_store_finding"),
            localization::text("kusto_studio.health.row_store_meaning"),
            None,
        ),
        Finding::ScaleOutRequired => (
            localization::text("kusto_studio.health.scale_out_finding"),
            localization::text("kusto_studio.health.scale_out_meaning"),
            None,
        ),
        Finding::CapacityFull { resource, total } => (
            match total {
                Some(total) => localization::format(
                    "kusto_studio.health.capacity_finding",
                    &[("operation", resource.clone()), ("total", count(*total))],
                ),
                None => localization::format(
                    "kusto_studio.health.capacity_unknown_total_finding",
                    &[("operation", resource.clone())],
                ),
            },
            localization::text("kusto_studio.health.capacity_meaning"),
            None,
        ),
        Finding::ViewUnhealthy { name } => (
            localization::format(
                "kusto_studio.health.view_unhealthy_finding",
                &[("view_name", name)],
            ),
            localization::text("kusto_studio.health.view_unhealthy_meaning"),
            None,
        ),
        Finding::ViewDisabled { name } => (
            localization::format(
                "kusto_studio.health.view_disabled_finding",
                &[("view_name", name)],
            ),
            localization::text("kusto_studio.health.view_disabled_meaning"),
            None,
        ),
        Finding::IngestionFailures { count: n } => (
            localization::format(
                "kusto_studio.health.ingestion_failures_finding",
                &[("count", count(*n))],
            ),
            localization::text("kusto_studio.health.ingestion_failures_meaning"),
            None,
        ),
        Finding::MergeFailures { count: n } => (
            localization::format(
                "kusto_studio.health.merge_failures_finding",
                &[("count", count(*n))],
            ),
            localization::text("kusto_studio.health.merge_failures_meaning"),
            None,
        ),
        Finding::ExportsLate { minutes } => (
            localization::format(
                "kusto_studio.health.exports_late_finding",
                &[("minutes", count(*minutes))],
            ),
            localization::text("kusto_studio.health.exports_late_meaning"),
            None,
        ),
        Finding::DataWarming => (
            localization::text("kusto_studio.health.warming_finding"),
            localization::text("kusto_studio.health.warming_meaning"),
            None,
        ),
    }
}

impl Render for HealthView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let s = Theme::scaled;
        let waiting = self.checks.waiting();
        kit::page(
            "kusto-health",
            localization::text("kusto_studio.health.title"),
            localization::text("kusto_studio.health.summary"),
        )
        .child(
            row().child(
                Button::new("kusto-health-refresh")
                    .small()
                    .outline()
                    .disabled(waiting)
                    .label(localization::text("kusto_studio.health.refresh_button"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.refresh(cx);
                        this.nodes.update(cx, |pane, cx| pane.refresh(cx));
                    })),
            ),
        )
        .child(self.verdict())
        .child(self.facts())
        .child(self.findings_block())
        .child(self.capacity_block())
        .child(self.nodes.clone())
        .children(self.all_values.clone().map(|grid| {
            div()
                .flex()
                .flex_col()
                .gap(px(s(6.0)))
                .child(heading(localization::text(
                    "kusto_studio.health.all_values_title",
                )))
                .child(div().h(px(s(300.0))).child(grid))
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extent_xray::model::FetchError;

    /// A denied check is named as unread, and the checks that did answer
    /// still give their findings.
    #[test]
    fn a_denied_check_never_reads_as_healthy() {
        let mut checks = Checks {
            diagnostics: Load::Error(FetchError::Denied("Forbidden".into())),
            capacity: Load::Ready(vec![CapacityRow {
                resource: "ingestions".into(),
                total: Some(2),
                consumed: Some(2),
                remaining: Some(0),
                origin: None,
            }]),
            views: Load::Ready(Vec::new()),
        };
        assert_eq!(
            checks.unread(),
            [localization::text("kusto_studio.health.check_diagnostics")]
        );
        assert_eq!(checks.findings().len(), 1);
        checks.diagnostics = Load::Ready(None);
        assert_eq!(checks.unread().len(), 1, "an empty answer is no answer");
        checks.diagnostics = Load::Ready(Some(Diagnostics::default()));
        assert_eq!(checks.unread().len(), 1, "nor is one that leaves it open");
        checks.diagnostics = Load::Ready(Some(Diagnostics {
            is_healthy: Some(true),
            ..Default::default()
        }));
        assert!(checks.unread().is_empty());
        checks.capacity = Load::Ready(Vec::new());
        assert_eq!(
            checks.unread(),
            [localization::text("kusto_studio.health.check_capacity")]
        );
    }
}
