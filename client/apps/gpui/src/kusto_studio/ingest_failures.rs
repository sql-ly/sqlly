//! What failed to load, grouped by error code, with what to do about each.

use gpui::prelude::*;
use gpui::{AnyElement, AnyView, App, Context, Window, div, px};
use gpui_component::Sizable as _;
use gpui_component::button::Button;
use sqlly_kusto::ingest_failures::{
    Advice, FailureKind, Failures, Group, detail_command, group, inspect_command, list_command,
    read,
};

use super::StudioContext;
use super::kit::{self, CancelOnDrop, Load};
use crate::localization::{count, format, text};
use crate::segmented::segmented_control;
use crate::theme::Theme;

struct FailuresView {
    ctx: StudioContext,
    hours: u32,
    /// `None` inside when the answer had no error codes.
    load: Load<Option<Failures>>,
    running: Option<CancelOnDrop>,
}

impl FailuresView {
    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.load = Load::Loading;
        let ctx = self.ctx.clone();
        let command = list_command(&ctx.database(), self.hours);
        self.running = Some(kit::run_read(&ctx, command, cx, |this, result, _| {
            this.running = None;
            this.load = match result {
                Ok(table) => {
                    Load::Ready(read(&table).map(|failures| group(&failures, table.truncated)))
                }
                Err(error) => Load::Error(error),
            };
        }));
        cx.notify();
    }

    fn render_group(&self, at: usize, group: &Group, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let (kind, color) = match group.kind {
            FailureKind::Permanent => (
                "kusto_studio.ingest_failures.kind.permanent",
                Theme::error(),
            ),
            FailureKind::Transient => (
                "kusto_studio.ingest_failures.kind.transient",
                Theme::warning(),
            ),
            FailureKind::Unknown => (
                "kusto_studio.ingest_failures.kind.not_reported",
                Theme::text_dim(),
            ),
        };
        let code = if group.code.is_empty() {
            text("kusto_studio.ingest_failures.group.no_code")
        } else {
            group.code.clone()
        };
        let when = |time: Option<chrono::DateTime<chrono::Utc>>| {
            time.map_or_else(
                || text("kusto_studio.ingest_failures.kind.not_reported"),
                |time| time.format("%Y-%m-%d %H:%M:%S UTC").to_string(),
            )
        };
        let detail = detail_command(&self.ctx.database(), &group.code, self.hours);
        let inspect = group
            .tables
            .iter()
            .find(|table| !table.is_empty())
            .and_then(|table| inspect_command(group.advice, table));
        let title = code.clone();
        let inspect_title = code.clone();
        div()
            .flex()
            .flex_col()
            .gap(px(s(4.0)))
            .p(px(s(10.0)))
            .rounded(px(s(6.0)))
            .border_1()
            .border_color(Theme::border())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(s(8.0)))
                    .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(format(
                        "kusto_studio.ingest_failures.group.title",
                        &[("code", code), ("count", count(group.count))],
                    )))
                    .child(div().text_color(color).child(text(kind))),
            )
            .child(text(advice_key(group.advice)))
            .when(group.from_update_policy, |d| {
                d.child(text("kusto_studio.ingest_failures.group.update_policy"))
            })
            .child(div().text_color(Theme::text_dim()).child(format(
                "kusto_studio.ingest_failures.group.span",
                &[
                    ("tables", group.tables.join(", ")),
                    ("first", when(group.first)),
                    ("last", when(group.last)),
                ],
            )))
            .when(!group.example.trim().is_empty(), |d| {
                d.child(
                    div()
                        .font_family(Theme::editor_font_family())
                        .text_size(px(Theme::font_size_ratio(0.85)))
                        .child(group.example.replace(['\n', '\r'], " ")),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(s(8.0)))
                    .child(
                        Button::new(("kusto-failures-detail", at))
                            .xsmall()
                            .outline()
                            .label(text("kusto_studio.ingest_failures.group.detail_button"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.ctx.open_kql(title.clone(), detail.clone(), cx);
                            })),
                    )
                    .children(inspect.map(|command| {
                        Button::new(("kusto-failures-inspect", at))
                            .xsmall()
                            .outline()
                            .label(text("kusto_studio.ingest_failures.group.inspect_button"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.ctx
                                    .open_kql(inspect_title.clone(), command.clone(), cx);
                            }))
                    })),
            )
            .into_any_element()
    }

    fn render_body(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let failures = match &self.load {
            Load::Idle | Load::Loading => return vec![kit::loading()],
            Load::Error(error) => return vec![kit::error_block(error)],
            Load::Ready(None) => {
                return vec![line(text("kusto_studio.ingest_failures.page.unreadable"))];
            }
            Load::Ready(Some(failures)) => failures,
        };
        if failures.total == 0 {
            return vec![line(text("kusto_studio.ingest_failures.page.none_found"))];
        }
        let total = |kind| count(failures.count_of(kind));
        let unknown = failures.count_of(FailureKind::Unknown);
        let mut out = Vec::new();
        if failures.truncated {
            out.push(line(format(
                "kusto_studio.shared.first_rows",
                &[("count", count(failures.total))],
            )));
        }
        out.push(
            kit::card_row()
                .child(kit::card(
                    text("kusto_studio.ingest_failures.kind.permanent"),
                    total(FailureKind::Permanent),
                    Some(text("kusto_studio.ingest_failures.page.permanent_note")),
                    (failures.count_of(FailureKind::Permanent) > 0).then(Theme::error),
                ))
                .child(kit::card(
                    text("kusto_studio.ingest_failures.kind.transient"),
                    total(FailureKind::Transient),
                    Some(text("kusto_studio.ingest_failures.page.transient_note")),
                    (failures.count_of(FailureKind::Transient) > 0).then(Theme::warning),
                ))
                // Without this card the others would not add up.
                .when(unknown > 0, |row| {
                    row.child(kit::card(
                        text("kusto_studio.ingest_failures.page.not_reported_title"),
                        count(unknown),
                        Some(text("kusto_studio.ingest_failures.page.not_reported_note")),
                        None,
                    ))
                })
                .into_any_element(),
        );
        for (at, group) in failures.groups.iter().enumerate() {
            out.push(self.render_group(at, group, cx));
        }
        out
    }
}

fn line(message: String) -> AnyElement {
    div().child(message).into_any_element()
}

fn advice_key(advice: Advice) -> &'static str {
    match advice {
        Advice::FixRecords => "kusto_studio.ingest_failures.advice.fix_records",
        Advice::FixFormat => "kusto_studio.ingest_failures.advice.fix_format",
        Advice::FixMapping => "kusto_studio.ingest_failures.advice.fix_mapping",
        Advice::FixTarget => "kusto_studio.ingest_failures.advice.fix_target",
        Advice::FixProperties => "kusto_studio.ingest_failures.advice.fix_properties",
        Advice::FixSource => "kusto_studio.ingest_failures.advice.fix_source",
        Advice::GrantStorageAccess => "kusto_studio.ingest_failures.advice.grant_storage",
        Advice::GrantDatabaseAccess => "kusto_studio.ingest_failures.advice.grant_database",
        Advice::SplitFile => "kusto_studio.ingest_failures.advice.split_file",
        Advice::FixUpdatePolicy => "kusto_studio.ingest_failures.advice.fix_policy",
        Advice::RetryUpdatePolicy => "kusto_studio.ingest_failures.advice.retry_policy",
        Advice::Retry => "kusto_studio.ingest_failures.advice.retry_load",
        Advice::SlowDown => "kusto_studio.ingest_failures.advice.slow_down",
        Advice::RetryLater => "kusto_studio.ingest_failures.advice.retry_later",
        Advice::NothingLost => "kusto_studio.ingest_failures.advice.nothing_lost",
        Advice::ReadDetails => "kusto_studio.ingest_failures.advice.read_details",
    }
}

impl Render for FailuresView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        let body = self.render_body(cx);
        kit::page(
            "kusto-ingest-failures",
            text("kusto_studio.rail.ingest_failures_item"),
            text("kusto_studio.ingest_failures.page.summary"),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(Theme::scaled(8.0)))
                .child(segmented_control(
                    "kusto-failures-range",
                    [
                        (24, text("kusto_studio.ingest_failures.page.last_day")),
                        (24 * 7, text("kusto_studio.ingest_failures.page.last_week")),
                        (
                            24 * 14,
                            text("kusto_studio.ingest_failures.page.last_two_weeks"),
                        ),
                    ],
                    self.hours,
                    move |hours, _, cx| {
                        this.update(cx, |this, cx| {
                            this.hours = hours;
                            this.refresh(cx);
                        });
                    },
                ))
                .child(
                    Button::new("kusto-failures-refresh")
                        .xsmall()
                        .outline()
                        .label(text("kusto_studio.shared.refresh_button"))
                        .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                ),
        )
        .children(body)
    }
}

pub fn build(ctx: StudioContext, _: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| {
        let mut view = FailuresView {
            ctx,
            hours: 24,
            load: Load::Idle,
            running: None,
        };
        view.refresh(cx);
        view
    })
    .into()
}
