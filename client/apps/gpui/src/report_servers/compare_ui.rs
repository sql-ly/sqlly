//! The open place next to another server or folder.

use sqlly_ssrs::compare::Side;
use sqlly_ssrs::library::Wanted;

use super::*;

impl ReportServersView {
    pub(super) fn compare(&mut self, cx: &mut Context<Self>) {
        let (Some(opened), Some(other)) = (self.opened.clone(), self.other.clone()) else {
            return;
        };
        let saved = self.saved.clone();
        let wanted = Wanted {
            security: self.security,
            subscriptions: self.subscriptions,
        };
        self.start(
            t("report_servers.jobs.comparing"),
            false,
            cx,
            move |reporter| work::compare_with(saved, opened, other, wanted, reporter),
            |this, result, _| match result {
                Ok(rows) => {
                    this.compared = Some(rows);
                    this.touch();
                }
                Err(error) => this.fail(&error),
            },
        );
    }

    pub(super) fn render_compare(&self, cx: &mut Context<Self>) -> AnyElement {
        let folder = match &self.other {
            Some(PlaceRef::Folder(folder)) => Some(folder.display().to_string()),
            _ => None,
        };
        let same_place = self.other.is_some() && self.other == self.place;
        let form = page()
            .flex_none()
            .child(
                row()
                    .child(t("report_servers.compare.with_label"))
                    .child(
                        div().w(s(240.0)).child(
                            Select::new(&self.other_select)
                                .small()
                                .disabled(self.profiles.is_empty())
                                .placeholder(t("report_servers.compare.server_placeholder")),
                        ),
                    )
                    .child(
                        Button::new("report-compare-folder")
                            .small()
                            .outline()
                            .label(t("report_servers.compare.folder_button"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.choose_folder(
                                    t("report_servers.compare.folder_prompt"),
                                    cx,
                                    |this, folder, cx| {
                                        this.other = Some(PlaceRef::Folder(folder));
                                        this.compared = None;
                                        this.selects_stale = true;
                                        cx.notify();
                                    },
                                );
                            })),
                    )
                    .children(folder.map(|f| div().text_color(Theme::text_dim()).child(f))),
            )
            .child(
                row()
                    .gap(s(16.0))
                    .child(toggle(
                        "report-compare-security",
                        t("report_servers.compare.security_checkbox"),
                        self.security,
                        false,
                        cx,
                        |this, on| this.security = on,
                    ))
                    .child(toggle(
                        "report-compare-subscriptions",
                        t("report_servers.compare.subscriptions_checkbox"),
                        self.subscriptions,
                        false,
                        cx,
                        |this, on| this.subscriptions = on,
                    ))
                    .child(toggle(
                        "report-compare-differences",
                        t("report_servers.compare.only_differences_checkbox"),
                        self.only_differences,
                        false,
                        cx,
                        |this, on| {
                            this.only_differences = on;
                            this.touch();
                        },
                    )),
            )
            .child(
                row()
                    .child(
                        Button::new("report-compare")
                            .small()
                            .primary()
                            .disabled(self.other.is_none() || same_place || self.busy())
                            .label(t("report_servers.compare.compare_button"))
                            .on_click(cx.listener(|this, _, _, cx| this.compare(cx))),
                    )
                    .when(same_place, |d| {
                        d.child(hint(t("report_servers.compare.same_place")))
                    })
                    .children(self.compared.as_ref().map(|rows| {
                        let same = rows.iter().filter(|r| r.side == Side::Same).count();
                        hint(tf(
                            "report_servers.compare.summary",
                            &[("same", count(same)), ("other", count(rows.len() - same))],
                        ))
                    }))
                    .children(self.compared.as_ref().and_then(|rows| {
                        let noted = rows
                            .iter()
                            .filter(|r| r.side == Side::Same && r.note.is_some())
                            .count();
                        (noted > 0).then(|| {
                            hint(tf(
                                "report_servers.compare.noted",
                                &[("count", count(noted))],
                            ))
                        })
                    })),
            );
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(form)
            .children(self.compared.as_ref().map(|rows| {
                self.grid(
                    &self.grids.compare,
                    || rows::compared(rows, self.only_differences),
                    cx,
                )
            }))
            .into_any_element()
    }
}
