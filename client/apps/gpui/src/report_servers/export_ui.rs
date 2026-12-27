//! Export to a folder of plain files.

use sqlly_ssrs::deploy::{ExportOptions, ExportReport};
use sqlly_ssrs::plan::{MissingLogin, TransferOptions};

use super::*;

impl ReportServersView {
    /// What to take, shared by export and deployment.
    pub(super) fn transfer_options(&self) -> TransferOptions {
        TransferOptions {
            scope: self.scope.paths(),
            dependencies: self.dependencies,
            security: self.security,
            subscriptions: self.subscriptions,
            ..TransferOptions::default()
        }
    }

    pub(super) fn export(&mut self, folder: PathBuf, cx: &mut Context<Self>) {
        let Some(opened) = self.opened.clone() else {
            return;
        };
        let options = ExportOptions {
            transfer: self.transfer_options(),
            remove_missing: self.remove_missing && !self.scope.some,
        };
        self.exported = None;
        let label = tf(
            "report_servers.jobs.exporting",
            &[("folder", folder.display().to_string())],
        );
        self.start(
            label,
            false,
            cx,
            move |reporter| work::export_to(opened, folder, options, reporter),
            |this, result, _| match result {
                Ok(report) => this.exported = Some(report),
                Err(error) => this.fail(&error),
            },
        );
    }

    /// The choices export and deployment have in common.
    pub(super) fn render_what(&self, cx: &mut Context<Self>) -> Div {
        div()
            .flex()
            .flex_col()
            .gap(s(10.0))
            .child(self.render_scope(cx))
            .child(toggle(
                "report-dependencies",
                t("report_servers.what.dependencies_checkbox"),
                self.dependencies,
                !self.scope.some,
                cx,
                |this, on| this.dependencies = on,
            ))
            .child(toggle(
                "report-security",
                t("report_servers.what.security_checkbox"),
                self.security,
                false,
                cx,
                |this, on| this.security = on,
            ))
            .child(toggle(
                "report-subscriptions",
                t("report_servers.what.subscriptions_checkbox"),
                self.subscriptions,
                false,
                cx,
                |this, on| this.subscriptions = on,
            ))
    }

    pub(super) fn render_export(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .size_full()
            .overflow_y_scrollbar()
            .child(
                page()
                    .child(hint(t("report_servers.export.intro")))
                    .child(self.render_what(cx))
                    .child(toggle(
                        "report-remove-missing",
                        t("report_servers.export.remove_missing_checkbox"),
                        self.remove_missing,
                        self.scope.some,
                        cx,
                        |this, on| this.remove_missing = on,
                    ))
                    .child(
                        row().child(
                            Button::new("report-export")
                                .small()
                                .primary()
                                .disabled(self.busy() || self.scope.is_empty())
                                .label(t("report_servers.export.export_button"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.choose_folder(
                                        t("report_servers.export.folder_prompt"),
                                        cx,
                                        |this, folder, cx| this.export(folder, cx),
                                    );
                                })),
                        ),
                    )
                    .children(self.exported.as_ref().map(|r| self.render_exported(r, cx))),
            )
            .into_any_element()
    }

    fn render_exported(&self, report: &ExportReport, cx: &mut Context<Self>) -> Div {
        let folder = report.folder.clone();
        div()
            .flex()
            .flex_col()
            .gap(s(6.0))
            .pt(s(10.0))
            .border_t_1()
            .border_color(Theme::border())
            .child(
                row()
                    .child(heading(if report.cancelled {
                        t("report_servers.export.stopped_title")
                    } else {
                        t("report_servers.export.done_title")
                    }))
                    .child(
                        Button::new("report-export-show")
                            .small()
                            .outline()
                            .label(t("report_servers.export.show_folder_button"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.show_folder(&folder);
                                cx.notify();
                            })),
                    ),
            )
            .child(div().child(tf(
                "report_servers.export.written",
                &[
                    ("count", count(report.written)),
                    ("folder", report.folder.display().to_string()),
                ],
            )))
            .when(report.removed > 0, |d| {
                d.child(div().child(tf(
                    "report_servers.export.removed",
                    &[("count", count(report.removed))],
                )))
            })
            .children(report.not_removed.as_ref().map(|why| {
                div()
                    .text_color(Theme::warning())
                    .child(rows::sentence(&say(why)))
            }))
            .children(render_left_out(report))
            .when(!report.passwords_in_reports.is_empty(), |d| {
                d.child(
                    div()
                        .text_color(Theme::warning())
                        .child(t("report_servers.export.typed_passwords")),
                )
                .children(
                    report
                        .passwords_in_reports
                        .iter()
                        .map(|p| div().child(p.clone())),
                )
            })
            .children(render_logins(
                t("report_servers.export.logins_heading"),
                &report.missing_logins,
            ))
    }

    pub(super) fn show_folder(&mut self, folder: &std::path::Path) {
        if let Err(error) = crate::reveal_path::reveal_in_file_manager(folder) {
            self.notice = Some(Notice {
                problem: true,
                text: tf(
                    "report_servers.notices.folder_not_shown",
                    &[
                        ("folder", folder.display().to_string()),
                        ("detail", error.to_string()),
                    ],
                ),
            });
        }
    }
}

/// Items that could not be read, and kinds no API can carry.
pub(super) fn render_left_out(report: &sqlly_ssrs::deploy::ExportReport) -> Option<Div> {
    let (failed, unsupported) = (&report.failed, &report.unsupported);
    if failed.is_empty() && unsupported.is_empty() && report.portal_unread.is_none() {
        return None;
    }
    Some(
        div()
            .flex()
            .flex_col()
            .gap(s(2.0))
            .child(
                div()
                    .text_color(Theme::error())
                    .child(t("report_servers.what.left_out_heading")),
            )
            .children(
                report
                    .portal_unread
                    .as_ref()
                    .map(|why| div().whitespace_normal().child(rows::sentence(&say(why)))),
            )
            .children(failed.iter().map(|(path, why)| {
                div()
                    .whitespace_normal()
                    .child(format!("{path}: {}", say(why)))
            }))
            .children(unsupported.iter().map(|path| {
                div().child(tf(
                    "report_servers.what.unsupported_item",
                    &[("path", path.as_str())],
                ))
            })),
    )
}

/// Passwords that did not come along: stored ones nobody can read back, and
/// those in connection strings, which files leave out.
pub(super) fn render_logins(title: String, logins: &[MissingLogin]) -> Option<Div> {
    let (typed, stored): (Vec<_>, Vec<_>) = logins.iter().partition(|l| l.in_connection_string);
    (!logins.is_empty()).then(|| {
        div()
            .flex()
            .flex_col()
            .gap(s(6.0))
            .children(render_sources(title, stored.into_iter()))
            .children(render_sources(
                t("report_servers.export.typed_heading"),
                typed.into_iter(),
            ))
    })
}

pub(super) fn render_sources<'a>(
    title: String,
    logins: impl ExactSizeIterator<Item = &'a MissingLogin>,
) -> Option<Div> {
    (logins.len() > 0).then(|| {
        div()
            .flex()
            .flex_col()
            .gap(s(2.0))
            .child(div().text_color(Theme::warning()).child(title))
            .children(logins.map(|login| {
                let user = login.user_name.clone().unwrap_or_default();
                div().child(format!("{}  {user}", login.key))
            }))
    })
}
