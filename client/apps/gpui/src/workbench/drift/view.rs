//! What Drift Guard shows.

use std::path::PathBuf;

use gpui::prelude::*;
use gpui::{AnyElement, ClipboardItem, Context, Div, Entity, Window, div, px};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::Input;
use gpui_component::select::Select;
use gpui_component::tab::{Tab, TabBar};
use gpui_component::{Disableable as _, Sizable as _};
use sqlly_core::DisplayMessage;
use sqlly_datatable::SqllyDataTable;
use sqlly_services::drift::baseline::secrets_warning;
use sqlly_services::drift::check::Severity;
use sqlly_services::drift::collect::never_read;
use sqlly_services::drift::compare::{Comparison, DriftKind, Outcome};
use sqlly_services::drift::reconcile::Direction;
use sqlly_services::drift::report::version_note;

use super::super::Surface;
use super::super::kit::{self, Load};
use super::{Checked, DriftGuard, Part, schedule_command, schedule_words};
use crate::localization::{format, message, text};
use crate::theme::Theme;

fn row() -> Div {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(Theme::scaled(8.0)))
}

fn note(content: String) -> Div {
    div().text_color(Theme::text_dim()).child(content)
}

fn field(label: String, control: impl IntoElement) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(Theme::scaled(4.0)))
        .w(px(Theme::scaled(280.0)))
        .child(note(label))
        .child(control)
}

fn grid_box(grid: Entity<SqllyDataTable>) -> Div {
    div()
        .h(px(Theme::scaled(380.0)))
        .w_full()
        .flex_shrink_0()
        .border_1()
        .border_color(Theme::border())
        .child(grid)
}

/// The path, or that none was chosen.
fn chosen_path(path: Option<&PathBuf>) -> Div {
    match path {
        Some(path) => div()
            .font_family(Theme::editor_font_family())
            .child(path.display().to_string()),
        None => note(text("workbench.drift.nothing_chosen")),
    }
}

impl DriftGuard {
    fn render_drift(&self, cx: &mut Context<Self>) -> Div {
        let busy = self.comparison.is_loading()
            || self.saved.is_loading()
            || self.script_read.is_loading();
        let ready = self.profile.is_some() && self.baseline.is_some();
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(12.0)))
            .child(
                row()
                    .items_end()
                    .child(field(
                        text("workbench.drift.connection_label"),
                        Select::new(&self.connection_select).w_full(),
                    ))
                    .children(
                        self.profile
                            .as_ref()
                            .and_then(|p| p.database.as_deref())
                            // Options behind it can hold a key.
                            .and_then(|d| d.split('?').next())
                            .filter(|d| !d.is_empty())
                            .map(|database| {
                                note(format(
                                    "workbench.drift.database_note",
                                    &[("database", database)],
                                ))
                            }),
                    ),
            )
            .child(
                row()
                    .child(
                        Button::new("drift-open-baseline")
                            .label(text("workbench.drift.choose_baseline"))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.choose(false, cx, |this, path, _| {
                                    this.forget_comparison();
                                    this.baseline = Some(path);
                                });
                            })),
                    )
                    .child(chosen_path(self.baseline.as_ref())),
            )
            .child(
                row()
                    .items_end()
                    .child(field(
                        text("workbench.drift.schemas_label"),
                        Input::new(&self.schemas_input).w_full(),
                    ))
                    .child(field(
                        text("workbench.drift.ignore_label"),
                        Input::new(&self.ignore_input).w_full(),
                    )),
            )
            .child(note(text("workbench.drift.scope_hint")))
            .child(
                row()
                    .child(
                        Button::new("drift-compare")
                            .primary()
                            .label(text("workbench.drift.compare"))
                            .disabled(busy || !ready)
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.compare(cx);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("drift-save")
                            .label(text("workbench.drift.save_baseline"))
                            .disabled(busy || self.profile.is_none())
                            .on_click(cx.listener(|this, _, _window, cx| this.save_baseline(cx))),
                    )
                    .when(busy, |row| {
                        row.child(
                            Button::new("drift-stop")
                                .label(text("workbench.drift.stop"))
                                .on_click(cx.listener(|this, _, _window, cx| {
                                    if this.script_read.is_loading() {
                                        this.drift_work = None;
                                        this.script_read = Load::Idle;
                                    } else {
                                        this.forget_comparison();
                                    }
                                    cx.notify();
                                })),
                        )
                    }),
            );
        if self.connections.is_empty() {
            body = body.child(note(text("workbench.drift.no_connections")));
        }
        body = match &self.saved {
            Load::Idle => body,
            Load::Loading => body.child(kit::loading()),
            Load::Error(error) => body.child(kit::error_block(error)),
            Load::Ready(saved) => body
                .child(format(
                    "workbench.drift.saved",
                    &[
                        ("count", saved.objects.to_string()),
                        ("path", saved.path.display().to_string()),
                    ],
                ))
                .when(!saved.lacks.is_empty(), |body| {
                    let lacks: Vec<String> = saved
                        .lacks
                        .iter()
                        .map(|(kind, why)| reason_line(kind, why))
                        .collect();
                    body.child(limits(text("workbench.drift.saved_incomplete"), &lacks))
                })
                .child(
                    div()
                        .text_color(Theme::warning())
                        .child(message(secrets_warning())),
                ),
        };
        body = match &self.comparison {
            Load::Idle => body,
            Load::Loading => body.child(kit::loading()),
            Load::Error(error) => body.child(kit::error_block(error)),
            Load::Ready(comparison) => body.child(self.render_comparison(comparison, cx)),
        };
        body.child(self.render_schedule(cx))
    }

    fn render_comparison(&self, comparison: &Comparison, cx: &mut Context<Self>) -> Div {
        let count = |kind| comparison.count(kind);
        let tint = |n: usize, color| (n > 0).then_some(color);
        let reading = self.script_read.is_loading();
        let (missing, extra, changed, unproven) = (
            count(DriftKind::Missing),
            count(DriftKind::Extra),
            count(DriftKind::Changed),
            count(DriftKind::Unproven),
        );
        let headline = match comparison.outcome() {
            Outcome::InSync => text("workbench.drift.in_sync"),
            Outcome::Drifted => text("workbench.drift.drifted"),
            Outcome::NotProven => text("workbench.drift.not_proven"),
        };
        let why: Vec<String> = comparison
            .limits
            .iter()
            .map(message)
            .chain(
                comparison
                    .not_compared
                    .iter()
                    .map(|(kind, why)| reason_line(kind, why)),
            )
            .collect();
        let card = |label: &str, n: usize, color| {
            kit::card(label.to_string(), n.to_string(), None, tint(n, color))
        };
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(12.0)))
            .when(self.changed_since, |body| {
                body.child(
                    div()
                        .text_color(Theme::warning())
                        .child(text("workbench.drift.changed_since")),
                )
            })
            .child(
                div()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(headline),
            )
            .child(
                kit::card_row()
                    .child(card(
                        &text("workbench.drift.status_missing"),
                        missing,
                        Theme::error(),
                    ))
                    .child(card(
                        &text("workbench.drift.status_extra"),
                        extra,
                        Theme::warning(),
                    ))
                    .child(card(
                        &text("workbench.drift.status_changed"),
                        changed,
                        Theme::warning(),
                    ))
                    .child(card(
                        &text("workbench.drift.status_unproven"),
                        unproven,
                        Theme::warning(),
                    ))
                    .child(kit::card(
                        text("workbench.drift.compared"),
                        comparison.compared.to_string(),
                        None,
                        None,
                    )),
            )
            .when(!why.is_empty(), |body| {
                body.child(limits(text("workbench.drift.limits"), &why))
            })
            .children(version_note(comparison).map(|why| note(message(why))))
            .children(self.drift_grid.clone().map(grid_box))
            .when(missing + extra + changed > 0, |body| {
                body.child(
                    row()
                        .child(
                            Button::new("drift-restore")
                                .label(text("workbench.drift.restore"))
                                .tooltip(text("workbench.drift.restore_hint"))
                                .disabled(reading)
                                .on_click(cx.listener(|this, _, _window, cx| {
                                    this.open_script(Direction::Restore, cx);
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("drift-adopt")
                                .label(text("workbench.drift.adopt"))
                                .tooltip(text("workbench.drift.adopt_hint"))
                                .disabled(reading)
                                .on_click(cx.listener(|this, _, _window, cx| {
                                    this.open_script(Direction::Adopt, cx);
                                    cx.notify();
                                })),
                        )
                        .child(
                            Checkbox::new("drift-drops")
                                .label(text("workbench.drift.include_drops"))
                                .checked(self.include_drops)
                                .on_click(cx.listener(|this, checked: &bool, _window, cx| {
                                    this.include_drops = *checked;
                                    cx.notify();
                                })),
                        ),
                )
            })
            .when(reading, |body| body.child(kit::loading()))
            .children(match &self.script_read {
                Load::Error(error) => Some(kit::error_block(error)),
                _ => None,
            })
            .child(note(format(
                "workbench.drift.never_compared",
                &[("list", message(never_read(comparison.engine)))],
            )))
    }

    fn render_schedule(&self, cx: &mut Context<Self>) -> Div {
        let (Some(baseline), Some(profile)) = (&self.baseline, &self.profile) else {
            return div();
        };
        let Some(command) = schedule_command(baseline, profile) else {
            return note(text("workbench.drift.schedule_by_hand"));
        };
        let copied = command.clone();
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(6.0)))
            .child(note(text("workbench.drift.schedule")))
            .child(
                div()
                    .font_family(Theme::editor_font_family())
                    .child(command),
            )
            .child(
                row()
                    .child(
                        Button::new("drift-copy")
                            .small()
                            .label(text("workbench.drift.copy"))
                            .on_click(move |_, _window, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(copied.clone()));
                            }),
                    )
                    .children(Surface::Jobs.is_released().then(|| {
                        Button::new("drift-jobs")
                            .small()
                            .label(text("workbench.drift.open_jobs"))
                            .on_click(cx.listener(|this, _, _window, cx| {
                                let (Some(baseline), Some(profile)) =
                                    (&this.baseline, &this.profile)
                                else {
                                    return;
                                };
                                let words = schedule_words(baseline, profile);
                                let name = format!("drift-{}", profile.name);
                                crate::workbench::jobs::open_with_command(
                                    &this.ctx, &name, words, cx,
                                );
                            }))
                    })),
            )
    }

    fn render_preflight(&self, cx: &mut Context<Self>) -> Div {
        let busy = self.report.is_loading();
        let body = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(12.0)))
            .child(
                row()
                    .items_end()
                    .child(field(
                        text("workbench.drift.engine_label"),
                        Select::new(&self.engine_select).w_full(),
                    ))
                    .child(field(
                        text("workbench.drift.version_label"),
                        Input::new(&self.version_input).w_full(),
                    )),
            )
            .child(
                row()
                    .child(
                        Button::new("preflight-folder")
                            .label(text("workbench.drift.choose_folder"))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.choose(true, cx, |this, path, cx| {
                                    this.migrations = Some(path);
                                    this.check_migrations(cx);
                                });
                            })),
                    )
                    .child(
                        Button::new("preflight-file")
                            .label(text("workbench.drift.choose_file"))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.choose(false, cx, |this, path, cx| {
                                    this.migrations = Some(path);
                                    this.check_migrations(cx);
                                });
                            })),
                    )
                    .child(chosen_path(self.migrations.as_ref())),
            )
            .child(
                row()
                    .child(
                        Button::new("preflight-check")
                            .primary()
                            .label(text("workbench.drift.check"))
                            .disabled(busy || self.migrations.is_none())
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.check_migrations(cx);
                                cx.notify();
                            })),
                    )
                    .child(note(text(if self.baseline.is_some() {
                        "workbench.drift.uses_baseline"
                    } else {
                        "workbench.drift.without_baseline"
                    }))),
            );
        match &self.report {
            Load::Idle => body,
            Load::Loading => body.child(kit::loading()),
            Load::Error(error) => body.child(kit::error_block(error)),
            Load::Ready(checked) => body.child(self.render_report(checked, cx)),
        }
    }

    fn render_report(&self, checked: &Checked, cx: &mut Context<Self>) -> Div {
        let report = &checked.report;
        let (errors, warnings, infos, unchecked) = (
            report.count(Severity::Error),
            report.count(Severity::Warning),
            report.count(Severity::Info),
            report.unchecked(),
        );
        let headline = if unchecked > 0 {
            text("workbench.drift.report_unchecked")
        } else if errors + warnings + infos > 0 {
            text("workbench.drift.report_findings")
        } else {
            text("workbench.drift.report_clean")
        };
        let tint = |n: usize, color| (n > 0).then_some(color);
        let engine = report.db.display_name();
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(12.0)))
            .child(
                div()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(headline),
            )
            .child(
                kit::card_row()
                    .child(kit::card(
                        text("workbench.drift.severity_error"),
                        errors.to_string(),
                        None,
                        tint(errors, Theme::error()),
                    ))
                    .child(kit::card(
                        text("workbench.drift.severity_warning"),
                        warnings.to_string(),
                        None,
                        tint(warnings, Theme::warning()),
                    ))
                    .child(kit::card(
                        text("workbench.drift.severity_info"),
                        infos.to_string(),
                        None,
                        None,
                    ))
                    .child(kit::card(
                        text("workbench.drift.severity_unchecked"),
                        unchecked.to_string(),
                        None,
                        tint(unchecked, Theme::warning()),
                    ))
                    .child(kit::card(
                        text("workbench.drift.statements"),
                        report.statements.to_string(),
                        None,
                        None,
                    )),
            )
            .children(checked.left_out.map(|baseline| {
                div().text_color(Theme::warning()).child(format(
                    "workbench.drift.baseline_left_out",
                    &[("baseline", baseline.display_name()), ("engine", engine)],
                ))
            }))
            .children(
                report
                    .version
                    .filter(|_| checked.version_from_baseline)
                    .map(|version| {
                        note(format(
                            "workbench.drift.version_from_baseline",
                            &[("version", version)],
                        ))
                    }),
            )
            .when(report.version.is_none(), |body| {
                body.child(note(text("workbench.drift.newest_assumed")))
            })
            .when(!report.has_lock_rules(), |body| {
                body.child(note(format(
                    "workbench.drift.no_lock_rules",
                    &[("engine", engine)],
                )))
            })
            .when(report.down_skipped > 0, |body| {
                body.child(note(format(
                    "workbench.drift.down_skipped",
                    &[("count", report.down_skipped)],
                )))
            })
            .children(self.report_grid.clone().map(|grid| {
                div()
                    .flex()
                    .flex_col()
                    .gap(px(Theme::scaled(8.0)))
                    .child(grid_box(grid))
                    .child(
                        row()
                            .child(
                                Button::new("preflight-page")
                                    .small()
                                    .label(text("workbench.drift.open_page"))
                                    .on_click(
                                        cx.listener(|this, _, _window, cx| this.open_page(cx)),
                                    ),
                            )
                            .child(note(text("workbench.drift.open_page_hint"))),
                    )
            }))
    }
}

/// A reason and the kind of object it is about, if it is about one.
fn reason_line(kind: &str, why: &DisplayMessage) -> String {
    if kind.is_empty() {
        message(why)
    } else {
        format!("{kind}: {}", message(why))
    }
}

/// A heading and the reasons under it.
fn limits(heading: String, reasons: &[String]) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(Theme::scaled(4.0)))
        .child(div().text_color(Theme::warning()).child(heading))
        .children(reasons.iter().map(|reason| note(reason.clone())))
        .into_any_element()
}

impl Render for DriftGuard {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        let tabs = TabBar::new("drift-parts")
            .underline()
            .selected_index(match self.part {
                Part::Drift => 0,
                Part::Preflight => 1,
            })
            .on_click(move |index: &usize, _window, app| {
                let part = if *index == 0 {
                    Part::Drift
                } else {
                    Part::Preflight
                };
                this.update(app, |view, cx| {
                    view.part = part;
                    cx.notify();
                });
            })
            .child(Tab::new().label(text("workbench.drift.part_drift")))
            .child(Tab::new().label(text("workbench.drift.part_preflight")));
        let (summary, body) = match self.part {
            Part::Drift => (text("workbench.drift.summary"), self.render_drift(cx)),
            Part::Preflight => (
                text("workbench.drift.preflight_summary"),
                self.render_preflight(cx),
            ),
        };
        kit::page("drift-page", text("workbench.drift.tab_title"), summary)
            .child(tabs)
            .child(body)
    }
}
