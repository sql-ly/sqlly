//! Every page but Rules.

use gpui::prelude::*;
use gpui::{Context, Div, div, px};
use gpui_component::Sizable as _;
use gpui_component::button::Button;
use gpui_component::checkbox::Checkbox;
use sqlly_core::kusto_monitor::{MonitorApi, MonitorOptions, is_timespan};
use sqlly_kusto::monitor::classic::{Note, to_workspace};
use sqlly_kusto::monitor::refs::{self, RefError, RefKind};
use sqlly_kusto::monitor::{Route, examples, offers, with_options};

use super::{
    MonitorView, Source, Span, area, choices, column, field, note, output, read, read_area, warning,
};
use crate::localization;
use crate::theme::Theme;

fn refusal(error: &RefError) -> String {
    match error {
        RefError::NoResource => localization::text("kusto_studio.monitor.refs_none"),
        RefError::TooMany(count) => localization::format(
            "kusto_studio.monitor.refs_many",
            &[
                ("count", localization::count(*count)),
                ("limit", localization::count(refs::MAX_RESOURCES)),
            ],
        ),
        RefError::BadId(id) => {
            localization::format("kusto_studio.monitor.refs_bad_id", &[("id", id)])
        }
        RefError::NoTable => localization::text("kusto_studio.monitor.refs_no_table"),
        RefError::BadCluster(cluster) if cluster.is_empty() => {
            localization::text("kusto_studio.monitor.refs_no_cluster")
        }
        RefError::BadCluster(cluster) => localization::format(
            "kusto_studio.monitor.refs_bad_cluster",
            &[("cluster", cluster)],
        ),
        RefError::NoDatabase => localization::text("kusto_studio.monitor.refs_no_database"),
    }
}

fn doubt(note: &Note) -> String {
    match note {
        Note::Removed(name) => {
            localization::format("kusto_studio.monitor.classic_removed", &[("name", name)])
        }
        Note::Ambiguous(name) => {
            localization::format("kusto_studio.monitor.classic_ambiguous", &[("name", name)])
        }
        Note::OwnName(name) => {
            localization::format("kusto_studio.monitor.classic_own_name", &[("name", name)])
        }
        Note::SuccessType => localization::text("kusto_studio.monitor.classic_success"),
        Note::OtherApp => localization::text("kusto_studio.monitor.classic_other_app"),
    }
}

impl MonitorView {
    pub(super) fn address_page(&self, cx: &mut Context<Self>) -> Div {
        let id = read(&self.fields.id, cx);
        let mut page = column()
            .child(note(localization::text(
                "kusto_studio.monitor.address_help",
            )))
            .child(field(
                localization::text("kusto_studio.monitor.address_id_label"),
                &self.fields.id,
            ))
            .child(
                Checkbox::new("kusto-monitor-app")
                    .checked(self.app_id)
                    .label(localization::text(
                        "kusto_studio.monitor.address_app_option",
                    ))
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.app_id = *checked;
                        cx.notify();
                    })),
            )
            .child(
                Checkbox::new("kusto-monitor-sentinel")
                    .checked(self.sentinel)
                    .label(localization::text(
                        "kusto_studio.monitor.address_sentinel_option",
                    ))
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.sentinel = *checked;
                        cx.notify();
                    })),
            );
        if !id.is_empty() {
            match offers(&id, self.app_id, self.sentinel) {
                Ok(found) => {
                    for offer in found {
                        let (key, text) = match offer.route {
                            Route::WorkspaceQueryApi => (
                                "kusto-monitor-address-api",
                                localization::text("kusto_studio.monitor.address_api"),
                            ),
                            Route::ResourceQueryApi => (
                                "kusto-monitor-address-resource",
                                localization::text("kusto_studio.monitor.address_api_resource"),
                            ),
                            Route::VirtualCluster => (
                                "kusto-monitor-address-cluster",
                                localization::text("kusto_studio.monitor.address_cluster"),
                            ),
                        };
                        page = page.child(div().child(text)).child(output(
                            key,
                            offer.address,
                            None,
                            cx,
                        ));
                    }
                }
                Err(_) => {
                    page = page.child(warning(localization::text(
                        "kusto_studio.monitor.address_invalid",
                    )));
                }
            }
        }
        page.child(div().child(localization::text(
            "kusto_studio.monitor.address_resource_graph",
        )))
        .child(output(
            "kusto-monitor-address-graph",
            "https://management.azure.com".to_string(),
            None,
            cx,
        ))
        .child(note(localization::text(
            "kusto_studio.monitor.address_defender",
        )))
    }

    /// The chosen time span; an error when the custom one cannot be read.
    fn chosen_span(&self, cx: &Context<Self>) -> Result<Option<String>, ()> {
        Ok(Some(
            match self.span {
                Span::None => return Ok(None),
                Span::Hour => "PT1H",
                Span::Day => "P1D",
                Span::Week => "P7D",
                Span::Month => "P30D",
                Span::Custom => {
                    let text = read(&self.fields.span, cx);
                    return if is_timespan(&text) {
                        Ok(Some(text))
                    } else {
                        Err(())
                    };
                }
            }
            .to_string(),
        ))
    }

    pub(super) fn span_page(&self, cx: &mut Context<Self>) -> Div {
        let options = vec![
            (
                Span::None,
                localization::text("kusto_studio.monitor.timespan_none"),
            ),
            (
                Span::Hour,
                localization::text("kusto_studio.monitor.timespan_hour"),
            ),
            (
                Span::Day,
                localization::text("kusto_studio.monitor.timespan_day"),
            ),
            (
                Span::Week,
                localization::text("kusto_studio.monitor.timespan_week"),
            ),
            (
                Span::Month,
                localization::text("kusto_studio.monitor.timespan_month"),
            ),
            (
                Span::Custom,
                localization::text("kusto_studio.monitor.timespan_custom"),
            ),
        ];
        let mut page = column()
            .child(note(localization::text(
                "kusto_studio.monitor.timespan_help",
            )))
            .child(note(localization::text(
                "kusto_studio.monitor.timespan_other_services",
            )));
        let on_cluster = self
            .connected
            .as_ref()
            .is_some_and(|a| a.host.api == MonitorApi::VirtualCluster);
        if on_cluster {
            page = page.child(warning(localization::text(
                "kusto_studio.monitor.timespan_on_cluster",
            )));
        }
        page = page.child(choices(
            "kusto-monitor-span",
            self.span,
            options,
            |this, span, _| this.span = span,
            cx,
        ));
        if self.span == Span::Custom {
            page = page.child(field(
                localization::text("kusto_studio.monitor.timespan_custom_label"),
                &self.fields.span,
            ));
        }
        page = page
            .child(
                Checkbox::new("kusto-monitor-search")
                    .checked(self.search)
                    .label(localization::text(
                        "kusto_studio.monitor.timespan_search_option",
                    ))
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.search = *checked;
                        cx.notify();
                    })),
            )
            .child(area(super::rules::query_label(), &self.span_query));
        match self.chosen_span(cx) {
            Err(()) => page.child(warning(localization::text(
                "kusto_studio.monitor.timespan_invalid",
            ))),
            Ok(None) if self.search => page.child(warning(localization::text(
                "kusto_studio.monitor.timespan_search_needs",
            ))),
            Ok(timespan) => {
                let query = read_area(&self.span_query, cx);
                if query.trim().is_empty() {
                    return page;
                }
                let text = with_options(
                    &query,
                    &MonitorOptions {
                        timespan,
                        search: self.search,
                    },
                );
                page.child(output(
                    "kusto-monitor-span-query",
                    text,
                    Some(localization::text("kusto_studio.monitor.timespan_tab")),
                    cx,
                ))
            }
        }
    }

    pub(super) fn across_page(&self, cx: &mut Context<Self>) -> Div {
        let options = vec![
            (
                Source::Azure(RefKind::Workspace),
                localization::text("kusto_studio.monitor.across_workspaces"),
            ),
            (
                Source::Azure(RefKind::App),
                localization::text("kusto_studio.monitor.across_apps"),
            ),
            (
                Source::Azure(RefKind::Resource),
                localization::text("kusto_studio.monitor.across_resources"),
            ),
            (
                Source::Cluster,
                localization::text("kusto_studio.monitor.across_cluster"),
            ),
            (
                Source::ResourceGraph,
                localization::text("kusto_studio.monitor.across_resource_graph"),
            ),
        ];
        let table = read(&self.fields.table, cx);
        let mut page = column().child(choices(
            "kusto-monitor-source",
            self.source,
            options,
            |this, source, _| this.source = source,
            cx,
        ));
        let result = match self.source {
            Source::Azure(kind) => {
                page = page
                    .child(note(localization::format(
                        "kusto_studio.monitor.across_help",
                        &[("limit", localization::count(refs::MAX_RESOURCES))],
                    )))
                    .child(area(
                        localization::text("kusto_studio.monitor.across_ids_label"),
                        &self.ids,
                    ));
                refs::across(kind, &refs::split_ids(&read_area(&self.ids, cx)), &table)
            }
            Source::Cluster => {
                page = page
                    .child(note(localization::text(
                        "kusto_studio.monitor.across_cluster_help",
                    )))
                    .child(field(
                        localization::text("kusto_studio.monitor.across_cluster_label"),
                        &self.fields.cluster,
                    ))
                    .child(field(
                        localization::text("kusto_studio.monitor.across_database_label"),
                        &self.fields.database,
                    ));
                refs::from_cluster(
                    &read(&self.fields.cluster, cx),
                    &read(&self.fields.database, cx),
                    &table,
                )
            }
            Source::ResourceGraph => {
                page = page.child(note(localization::text(
                    "kusto_studio.monitor.across_resource_graph_help",
                )));
                refs::with_resource_graph(&table)
            }
        };
        page = page.child(field(
            localization::text("kusto_studio.monitor.across_table_label"),
            &self.fields.table,
        ));
        match result {
            Ok(query) => page.child(output(
                "kusto-monitor-across",
                query,
                Some(localization::text("kusto_studio.monitor.across_tab")),
                cx,
            )),
            Err(error) => page.child(note(refusal(&error))),
        }
    }

    pub(super) fn classic_page(&self, cx: &mut Context<Self>) -> Div {
        let mut page = column()
            .child(note(localization::text(
                "kusto_studio.monitor.classic_help",
            )))
            .child(area(super::rules::query_label(), &self.classic));
        let query = read_area(&self.classic, cx);
        if query.trim().is_empty() {
            return page;
        }
        let rewrite = to_workspace(&query);
        for doubtful in &rewrite.notes {
            page = page.child(warning(doubt(doubtful)));
        }
        if rewrite.changes.is_empty() {
            return if rewrite.notes.is_empty() {
                page.child(note(localization::text(
                    "kusto_studio.monitor.classic_nothing",
                )))
            } else {
                page
            };
        }
        let changes: Vec<String> = rewrite
            .changes
            .iter()
            .map(|(old, new)| format!("{old} → {new}"))
            .collect();
        page.child(output(
            "kusto-monitor-classic",
            rewrite.text,
            Some(localization::text("kusto_studio.monitor.classic_tab")),
            cx,
        ))
        .child(note(localization::format(
            "kusto_studio.monitor.classic_changed",
            &[("changes", changes.join(", "))],
        )))
    }

    pub(super) fn examples_page(&self, cx: &mut Context<Self>) -> Div {
        let found = [
            (
                localization::text("kusto_studio.monitor.example_failed_requests"),
                examples::FAILED_REQUESTS,
            ),
            (
                localization::text("kusto_studio.monitor.example_slow_requests"),
                examples::SLOW_REQUESTS,
            ),
            (
                localization::text("kusto_studio.monitor.example_exceptions"),
                examples::EXCEPTIONS,
            ),
            (
                localization::text("kusto_studio.monitor.example_dependencies"),
                examples::DEPENDENCIES,
            ),
            (
                localization::text("kusto_studio.monitor.example_heartbeat"),
                examples::HEARTBEAT,
            ),
            (
                localization::text("kusto_studio.monitor.example_activity"),
                examples::ACTIVITY,
            ),
            (
                localization::text("kusto_studio.monitor.example_sign_ins"),
                examples::SIGN_INS,
            ),
            (
                localization::text("kusto_studio.monitor.example_resources"),
                examples::RESOURCES,
            ),
        ];
        column()
            .child(note(localization::text(
                "kusto_studio.monitor.examples_help",
            )))
            .children(
                found
                    .into_iter()
                    .enumerate()
                    .map(|(i, (title, query))| {
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(Theme::scaled(10.0)))
                            .child(
                                Button::new(("kusto-monitor-example", i))
                                    .small()
                                    .outline()
                                    .label(title.clone())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.ctx.open_kql(title.clone(), query, cx);
                                    })),
                            )
                            .child(
                                div()
                                    .font_family(Theme::editor_font_family())
                                    .text_color(Theme::text_dim())
                                    .child(query.lines().next().unwrap_or_default()),
                            )
                    })
                    .collect::<Vec<_>>(),
            )
    }

    pub(super) fn volume_page(&self) -> Div {
        let page = column().child(note(localization::text("kusto_studio.monitor.volume_help")));
        match &self.volume {
            Some(pane) => page.child(pane.clone()),
            None => page.child(note(localization::text(
                "kusto_studio.monitor.volume_needs",
            ))),
        }
    }
}
