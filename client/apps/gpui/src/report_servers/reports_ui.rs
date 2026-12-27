//! Every report with its data sources, queries, parameters and subscriptions.

use sqlly_ssrs::report::ReportEntry;

use super::*;
use crate::tool_dialog::selected_source_row;

impl ReportServersView {
    pub(super) fn render_reports(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(opened) = &self.opened else {
            return self.render_nothing_open();
        };
        let inventory = &opened.inventory;
        if inventory.entries.is_empty() {
            return page()
                .child(heading(t("report_servers.reports.empty_title")))
                .child(hint(t("report_servers.reports.empty_body")))
                .into_any_element();
        }
        let grid = self.grid(&self.grids.reports, || rows::reports(inventory), cx);
        let picked = self
            .grids
            .reports
            .grid()
            .and_then(|grid| selected_source_row(&grid, cx))
            .and_then(|at| inventory.entries.get(at));
        let summary = tf(
            "report_servers.reports.summary",
            &[
                ("reports", count(inventory.entries.len())),
                ("items", count(inventory.items.len())),
            ],
        );
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex_none()
                    .px(s(16.0))
                    .py(s(8.0))
                    .text_color(Theme::text_dim())
                    .child(summary),
            )
            .child(grid)
            .child(
                div()
                    .h(s(280.0))
                    .flex_none()
                    .border_t_1()
                    .border_color(Theme::border())
                    .overflow_y_scrollbar()
                    .child(match picked {
                        Some(entry) => self.render_entry(entry, cx),
                        None => page().child(hint(t("report_servers.reports.pick_hint"))),
                    }),
            )
            .into_any_element()
    }

    fn render_entry(&self, entry: &ReportEntry, cx: &mut Context<Self>) -> Div {
        let line = |label: String, value: String| {
            div()
                .flex()
                .flex_row()
                .gap(s(8.0))
                .child(div().flex_none().text_color(Theme::text_dim()).child(label))
                .child(div().min_w_0().whitespace_normal().child(value))
        };
        let sources = entry.sources.iter().map(|source| {
            let what = match (&source.shared_path, &source.definition) {
                _ if source.broken => t("report_servers.reports.broken_source"),
                (Some(path), _) => path.clone(),
                (None, Some(d)) => sqlly_ssrs::rdl::redact_connect_string(&d.connect_string).0,
                (None, None) => String::new(),
            };
            line(source.name.clone(), what)
        });
        let queries = entry.datasets.iter().enumerate().map(|(ix, dataset)| {
            let place = [dataset.server.clone(), dataset.database.clone()]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" / ");
            let query = dataset.command_text.clone();
            div()
                .flex()
                .flex_col()
                .gap(s(4.0))
                .child(
                    row()
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(dataset.name.clone()),
                        )
                        .child(
                            div()
                                .text_color(Theme::text_dim())
                                .child(dataset.shared_path.clone().unwrap_or(place)),
                        )
                        .when(!query.is_empty(), |d| {
                            d.child(
                                Button::new(("report-open-query", ix))
                                    .xsmall()
                                    .outline()
                                    .label(t("report_servers.reports.open_query_button"))
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.emit(ReportServersEvent::OpenSql(query.clone()));
                                    })),
                            )
                        }),
                )
                .when(!dataset.command_text.is_empty(), |d| {
                    d.child(
                        div()
                            .p(s(8.0))
                            .rounded(s(4.0))
                            .bg(Theme::row_hover())
                            .font_family(Theme::editor_font_family())
                            .whitespace_normal()
                            .child(excerpt(&dataset.command_text)),
                    )
                })
        });
        let parameters = entry
            .definition
            .parameters
            .iter()
            .map(|p| p.name.clone())
            .collect::<Vec<_>>()
            .join(", ");
        let subscriptions = entry.subscriptions.iter().map(|sub| {
            let mut parts = vec![sub.delivery_extension.clone()];
            parts.extend(sub.shared_schedule.clone());
            parts.extend(sub.status.clone());
            line(
                sub.description.clone().unwrap_or_default(),
                parts.join(" · "),
            )
        });
        page()
            .child(heading(entry.path.clone()))
            .children(
                entry
                    .description
                    .clone()
                    .filter(|d| !d.is_empty())
                    .map(hint),
            )
            .children(
                entry
                    .problem
                    .as_ref()
                    .map(|p| div().text_color(Theme::error()).child(say(p))),
            )
            .children(
                entry
                    .link
                    .clone()
                    .map(|link| line(t("report_servers.reports.link_label"), link)),
            )
            .when(!entry.sources.is_empty(), |d| {
                d.child(heading(t("report_servers.reports.sources_heading")))
                    .children(sources)
            })
            .when(!entry.datasets.is_empty(), |d| {
                d.child(heading(t("report_servers.reports.queries_heading")))
                    .children(queries)
            })
            .when(!parameters.is_empty(), |d| {
                d.child(line(
                    t("report_servers.reports.parameters_label"),
                    parameters,
                ))
            })
            .when(!entry.subscriptions.is_empty(), |d| {
                d.child(heading(t("report_servers.reports.subscriptions_heading")))
                    .children(subscriptions)
            })
    }
}

/// The start of a long query; the button opens all of it.
fn excerpt(text: &str) -> String {
    const LINES: usize = 40;
    const CHARS: usize = 4000;
    let mut out: String = text.lines().take(LINES).collect::<Vec<_>>().join("\n");
    if let Some((at, _)) = out.char_indices().nth(CHARS) {
        out.truncate(at);
    }
    if out.len() < text.trim_end().len() {
        out.push_str("\n…");
    }
    out
}
