//! What to look at before moving to Power BI Report Server.

use sqlly_ssrs::readiness::Level;

use super::*;

/// Items listed under a finding before "and N more".
const SHOWN: usize = 12;

impl ReportServersView {
    pub(super) fn render_upgrade(&self, _cx: &mut Context<Self>) -> AnyElement {
        let Some(opened) = &self.opened else {
            return self.render_nothing_open();
        };
        let rows = opened.findings.iter().enumerate().map(|(ix, finding)| {
            let color = match finding.level {
                Level::Blocker => Theme::error(),
                Level::Action => Theme::warning(),
                Level::Info => Theme::text_dim(),
            };
            let more = finding.items.len().saturating_sub(SHOWN);
            let url = finding.source.clone();
            div()
                .flex()
                .flex_col()
                .gap(s(4.0))
                .py(s(10.0))
                .border_b_1()
                .border_color(Theme::border())
                .child(
                    row()
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(color)
                                .child(rows::level(finding.level)),
                        )
                        .child(heading(say(&finding.title)))
                        .when(!finding.items.is_empty(), |d| {
                            d.child(
                                div()
                                    .text_color(Theme::text_dim())
                                    .child(count(finding.items.len())),
                            )
                        }),
                )
                .child(hint(say(&finding.detail)))
                .children(
                    finding
                        .items
                        .iter()
                        .take(SHOWN)
                        .map(|path| div().pl(s(12.0)).child(path.clone())),
                )
                .when(more > 0, |d| {
                    d.child(div().pl(s(12.0)).text_color(Theme::text_dim()).child(tf(
                        "report_servers.upgrade.more_items",
                        &[("count", count(more))],
                    )))
                })
                .children(url.map(|url| {
                    row().child(
                        Button::new(("report-upgrade-source", ix))
                            .xsmall()
                            .link()
                            .label(t("report_servers.upgrade.source_button"))
                            .on_click(move |_, _, app| app.open_url(&url)),
                    )
                }))
        });
        div()
            .size_full()
            .overflow_y_scrollbar()
            .child(
                page()
                    .child(hint(t("report_servers.upgrade.intro")))
                    .children(rows),
            )
            .into_any_element()
    }
}
