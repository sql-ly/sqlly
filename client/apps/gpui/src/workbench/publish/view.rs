//! What the Publish surface draws.

use std::sync::Arc;

use gpui::prelude::*;
use gpui::{AnyElement, Context, Render, Window, div, px};
use gpui_component::Disableable as _;
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::Input;
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};
use sqlly_services::notebook::{Cell, CellKind};
use sqlly_services::publish::spec::can_publish;
use sqlly_services::publish::{CellChoice, HeldReason, Layout, PublishSpec, Takeaway};

use super::super::Surface;
use super::super::kit::{self, Load};
use super::model::{self, SharedSource};
use super::{Inputs, PublishView, Status, Target, say, t};
use crate::localization;
use crate::theme::Theme;

fn held_text(reason: HeldReason) -> String {
    t(match reason {
        HeldReason::Masked => "workbench.publish.held_masked",
        HeldReason::MaskingIsOn => "workbench.publish.held_masking_is_on",
        HeldReason::Untraced => "workbench.publish.held_untraced",
        HeldReason::NotListed => "workbench.publish.held_not_listed",
        HeldReason::HidesRows => "workbench.publish.held_hides_rows",
        HeldReason::Collapsed => "workbench.publish.held_collapsed",
        HeldReason::Gone => "workbench.publish.held_gone",
        HeldReason::NoResult => "workbench.publish.held_no_result",
        HeldReason::NeedsHeld => "workbench.publish.held_needs_held",
        HeldReason::Unsupported => "workbench.publish.held_unsupported",
        HeldReason::QuotesSql => "workbench.publish.held_quotes_sql",
        HeldReason::FilterNotShown => "workbench.publish.held_filter",
        HeldReason::ParameterClosed => "workbench.publish.held_parameter",
    })
}

impl PublishView {
    fn row(label: String, control: impl IntoElement) -> gpui::Div {
        let s = Theme::scaled;
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(s(10.0)))
            .child(
                div()
                    .w(px(s(190.0)))
                    .flex_shrink_0()
                    .text_color(Theme::text_dim())
                    .child(label),
            )
            .child(div().flex_1().min_w_0().max_w(px(s(520.0))).child(control))
    }

    fn heading(text: String) -> gpui::Div {
        div()
            .pt(px(Theme::scaled(8.0)))
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .child(text)
    }

    fn note(text: String) -> gpui::Div {
        div().text_color(Theme::text_dim()).child(text)
    }

    fn render_runs(&self, source: &SharedSource, cx: &mut Context<Self>) -> AnyElement {
        let name = |run: &model::Run| {
            crate::localization::format(
                "workbench.publish.run_at",
                &[(
                    "time",
                    run.record
                        .started_at
                        .with_timezone(&chrono::Local)
                        .format("%Y-%m-%d %H:%M")
                        .to_string(),
                )],
            )
        };
        let Some(chosen) = source.runs.get(self.run) else {
            return Self::note(t("workbench.publish.no_runs")).into_any_element();
        };
        let names: Vec<String> = source.runs.iter().take(20).map(name).collect();
        let (this, current) = (cx.entity(), self.run);
        let label = name(chosen);
        Button::new("publish-run")
            .outline()
            .small()
            .label(label.clone())
            .accessibility_label(label)
            .dropdown_menu(move |mut menu, _, _| {
                for (at, name) in names.iter().enumerate() {
                    let this = this.clone();
                    menu = menu.item(
                        PopupMenuItem::new(name.clone())
                            .checked(at == current)
                            .on_click(move |_, _, app| {
                                this.update(app, |this, cx| {
                                    this.run = at;
                                    this.refresh(cx);
                                });
                            }),
                    );
                }
                menu
            })
            .into_any_element()
    }

    fn render_layout(&self, cx: &mut Context<Self>) -> AnyElement {
        let name = |layout: Layout| {
            t(match layout {
                Layout::Executive => "workbench.publish.layout_executive",
                Layout::Document => "workbench.publish.layout_document",
            })
        };
        let (this, current) = (cx.entity(), self.spec.layout);
        Button::new("publish-layout")
            .outline()
            .small()
            .label(name(current))
            .accessibility_label(name(current))
            .dropdown_menu(move |mut menu, _, _| {
                for layout in [Layout::Executive, Layout::Document] {
                    let this = this.clone();
                    menu = menu.item(
                        PopupMenuItem::new(name(layout))
                            .checked(layout == current)
                            .on_click(move |_, _, app| {
                                this.update(app, |this, cx| {
                                    this.change(cx, |spec| spec.layout = layout);
                                });
                            }),
                    );
                }
                menu
            })
            .into_any_element()
    }

    fn render_takeaway(
        &self,
        at: usize,
        choice: &CellChoice,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let name = |takeaway: &Takeaway| {
            t(match takeaway {
                Takeaway::Auto => "workbench.publish.takeaway_auto",
                Takeaway::Off => "workbench.publish.takeaway_off",
                Takeaway::Text(_) => "workbench.publish.takeaway_own",
            })
        };
        let (this, id, current) = (cx.entity(), choice.id.clone(), choice.takeaway.clone());
        let label = name(&current);
        let menu = Button::new(("publish-takeaway", at))
            .ghost()
            .small()
            .label(label.clone())
            .accessibility_label(label)
            .dropdown_menu(move |mut menu, _, _| {
                for option in [Takeaway::Auto, Takeaway::Text(String::new()), Takeaway::Off] {
                    let same = std::mem::discriminant(&option) == std::mem::discriminant(&current);
                    let (this, id) = (this.clone(), id.clone());
                    menu = menu.item(PopupMenuItem::new(name(&option)).checked(same).on_click(
                        move |_, _, app| {
                            this.update(app, |this, cx| {
                                this.set_takeaway(&id, option.clone(), cx);
                            });
                        },
                    ));
                }
                menu
            });
        let input = self
            .inputs
            .as_ref()
            .and_then(|inputs| inputs.takeaways.get(&choice.id))
            .filter(|_| matches!(choice.takeaway, Takeaway::Text(_)));
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(Theme::scaled(8.0)))
            .child(menu)
            .children(input.map(|input| div().flex_1().min_w_0().child(Input::new(input))))
            .into_any_element()
    }

    fn render_cell(
        &self,
        at: usize,
        cell: &Cell,
        source: &SharedSource,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let s = Theme::scaled;
        let choice = self.spec.cells.iter().find(|c| c.id == cell.id);
        let toggled = cell.clone();
        let mut out = div().flex().flex_col().gap(px(s(4.0))).child(
            Checkbox::new(("publish-cell", at))
                .label(cell_name(cell))
                .checked(choice.is_some())
                .disabled(cell.collapsed)
                .on_click(cx.listener(move |this, on: &bool, _, cx| {
                    this.toggle_cell(&toggled, *on, cx);
                })),
        );
        if cell.collapsed {
            return out
                .child(Self::note(t("workbench.publish.held_collapsed")).pl(px(s(24.0))))
                .into_any_element();
        }
        let Some(choice) = choice.filter(|_| cell.kind != CellKind::Markdown) else {
            return out.into_any_element();
        };
        let (mut columns, may_choose) = source.columns(self.run, cell);
        // One the author listed and the result no longer has is shown, so it
        // can be taken off the list.
        for name in &choice.columns {
            if may_choose && !columns.contains(name) {
                columns.push(name.clone());
            }
        }
        if may_choose {
            let mut row = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(s(12.0)))
                .pl(px(s(24.0)));
            for (n, name) in columns.into_iter().enumerate() {
                let (id, column) = (cell.id.clone(), name.clone());
                row = row.child(
                    Checkbox::new(gpui::SharedString::from(format!("publish-column-{at}-{n}")))
                        .checked(choice.columns.contains(&name))
                        .label(one_line(&name))
                        .on_click(cx.listener(move |this, on: &bool, _, cx| {
                            let (on, column) = (*on, column.clone());
                            this.change(cx, |spec| {
                                if let Some(choice) = spec.cells.iter_mut().find(|c| c.id == id) {
                                    choice.columns.retain(|c| *c != column);
                                    if on {
                                        choice.columns.push(column);
                                    }
                                }
                            });
                        })),
                );
            }
            out = out.child(row);
        } else {
            let text = localization::format(
                "workbench.publish.drawn_from",
                &[("columns", one_line(&columns.join(", ")))],
            );
            out = out.child(Self::note(text).pl(px(s(24.0))));
        }
        out.child(
            div()
                .pl(px(s(24.0)))
                .child(self.render_takeaway(at, choice, cx)),
        )
        .into_any_element()
    }

    /// Check boxes that put names on a list of the settings and take them off.
    fn name_checks(
        &self,
        id: &'static str,
        names: Vec<(String, String)>,
        list: fn(&mut PublishSpec) -> &mut Vec<String>,
        chosen: &[String],
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let mut row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(px(Theme::scaled(12.0)));
        for (n, (name, label)) in names.into_iter().enumerate() {
            row = row.child(
                Checkbox::new((id, n))
                    .label(one_line(&label))
                    .checked(chosen.contains(&name))
                    .on_click(cx.listener(move |this, on: &bool, _, cx| {
                        let (on, name) = (*on, name.clone());
                        this.change(cx, |spec| {
                            let list = list(spec);
                            list.retain(|n| *n != name);
                            if on {
                                list.push(name);
                            }
                        });
                    })),
            );
        }
        row
    }

    fn render_pickers(&self, source: &SharedSource, cx: &mut Context<Self>) -> gpui::Div {
        let mut columns: Vec<(String, String)> = Vec::new();
        for cell in &source.doc.cells {
            // Only a table's rows are in the file, so only they can be
            // filtered in it.
            if !matches!(cell.kind, CellKind::Sql | CellKind::Table) {
                continue;
            }
            let listed = self.spec.cells.iter().find(|c| c.id == cell.id);
            for name in listed.into_iter().flat_map(|c| &c.columns) {
                if !columns.iter().any(|(n, _)| n == name) {
                    columns.push((name.clone(), name.clone()));
                }
            }
        }
        let mut out = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(6.0)))
            .child(Self::heading(t("workbench.publish.filters")));
        out = if columns.is_empty() {
            out.child(Self::note(t("workbench.publish.filters_none")))
        } else {
            out.child(self.name_checks(
                "publish-filter",
                columns,
                |spec| &mut spec.filters,
                &self.spec.filters,
                cx,
            ))
        };
        let parameters: Vec<(String, String)> = source
            .doc
            .parameters
            .iter()
            .filter(|def| !def.is_redacted())
            .map(|def| {
                let label = match def.label.trim() {
                    "" => def.name.clone(),
                    label => label.to_string(),
                };
                (def.name.clone(), label)
            })
            .collect();
        if parameters.is_empty() {
            return out;
        }
        out.child(Self::heading(t("workbench.publish.parameters")))
            .child(Self::note(t("workbench.publish.parameters_note")))
            .child(self.name_checks(
                "publish-parameter",
                parameters.clone(),
                |spec| &mut spec.parameters,
                &self.spec.parameters,
                cx,
            ))
            .child(Self::heading(t("workbench.publish.locked")))
            .child(Self::note(t("workbench.publish.locked_note")))
            .child(self.name_checks(
                "publish-locked",
                parameters,
                |spec| &mut spec.locked_parameters,
                &self.spec.locked_parameters,
                cx,
            ))
    }

    fn render_preview(&self) -> AnyElement {
        let manifest = match &self.preview {
            Load::Idle => return div().into_any_element(),
            Load::Loading => return kit::loading(),
            Load::Error(error) => return kit::error_block(error),
            Load::Ready(Err(problem)) => {
                return div()
                    .text_color(Theme::error())
                    .child(say(problem))
                    .into_any_element();
            }
            Load::Ready(Ok(manifest)) => manifest,
        };
        let age = match manifest.as_of {
            Some(at) => at
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string(),
            None => t("workbench.publish.age_unknown"),
        };
        let cards = kit::card_row()
            .child(kit::card(
                t("workbench.publish.card_rows"),
                manifest.rows().to_string(),
                None,
                None,
            ))
            .child(kit::card(t("workbench.publish.card_age"), age, None, None))
            .child(kit::card(
                t("workbench.publish.card_held"),
                manifest.held.len().to_string(),
                None,
                None,
            ));
        let mut out = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(4.0)))
            .child(cards)
            .child(Self::heading(t("workbench.publish.in_file")));
        for cell in &manifest.cells {
            let mut line = cell.name.clone();
            if !cell.columns.is_empty() {
                let columns = cell.columns.join(", ");
                line = match cell.of {
                    Some(of) => localization::format(
                        "workbench.publish.line_part",
                        &[
                            ("name", line),
                            ("rows", cell.rows.to_string()),
                            ("total", of.to_string()),
                            ("columns", columns),
                        ],
                    ),
                    None => localization::format(
                        "workbench.publish.line_rows",
                        &[
                            ("name", line),
                            ("rows", cell.rows.to_string()),
                            ("columns", columns),
                        ],
                    ),
                };
            } else if !cell.drawn_from.is_empty() {
                let columns = cell.drawn_from.join(", ");
                line = localization::format(
                    "workbench.publish.line_drawn",
                    &[("name", line), ("columns", columns)],
                );
            }
            out = out.child(div().child(one_line(&line)));
            if cell.unpivoted {
                out = out.child(Self::note(localization::format(
                    "workbench.publish.line_unpivoted",
                    &[("name", one_line(&cell.name))],
                )));
            }
            if cell.unsorted {
                out = out.child(Self::note(localization::format(
                    "workbench.publish.line_unsorted",
                    &[("name", one_line(&cell.name))],
                )));
            }
        }
        out = out.child(Self::heading(t("workbench.publish.kept_back")));
        if manifest.held.is_empty() {
            return out
                .child(Self::note(t("workbench.publish.kept_back_none")))
                .into_any_element();
        }
        for held in &manifest.held {
            let place: Vec<&str> = [held.cell.as_deref(), held.name.as_deref()]
                .into_iter()
                .flatten()
                .collect();
            out = out.child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(Theme::scaled(10.0)))
                    .child(one_line(&place.join(" / ")))
                    .child(Self::note(held_text(held.reason))),
            );
        }
        out.into_any_element()
    }

    fn render_actions(&self, source: &SharedSource, cx: &mut Context<Self>) -> gpui::Div {
        let s = Theme::scaled;
        let ready = matches!(self.preview, Load::Ready(Ok(_))) && self.saving.is_none();
        let command = model::refresh_command(&crate::cli_command::cli_path(), &source.path);
        div()
            .flex()
            .flex_col()
            .gap(px(s(8.0)))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(s(8.0)))
                    .child(
                        Button::new("publish-save-page")
                            .primary()
                            .label(t("workbench.publish.save_page"))
                            .disabled(!ready)
                            .on_click(cx.listener(|this, _, _, cx| this.save(Target::Page, cx))),
                    )
                    .child(
                        Button::new("publish-save-package")
                            .label(t("workbench.publish.save_package"))
                            .disabled(!ready)
                            .on_click(cx.listener(|this, _, _, cx| this.save(Target::Package, cx))),
                    ),
            )
            .child(Self::note(t("workbench.publish.package_note")))
            .child(Self::note(t("workbench.publish.live_license")))
            .children(self.status.as_ref().map(|status| match status {
                Status::Done(text) => div().child(text.clone()),
                Status::Failed(problem) => div().text_color(Theme::error()).child(say(problem)),
            }))
            .child(Self::heading(t("workbench.publish.refresh")))
            .child(Self::note(t("workbench.publish.refresh_note")))
            .child(
                div()
                    .font_family(Theme::editor_font_family())
                    .child(one_line(&command)),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(s(8.0)))
                    .child(
                        Button::new("publish-copy-command")
                            .small()
                            .label(t("workbench.publish.copy_command"))
                            .on_click(cx.listener(|this, _, _, cx| this.copy_command(cx))),
                    )
                    .children(Surface::Jobs.is_released().then(|| {
                        Button::new("publish-open-jobs")
                            .small()
                            .label(t("workbench.publish.open_jobs"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.ctx.open_surface(Surface::Jobs, cx);
                            }))
                    })),
            )
    }

    fn render_settings(&self, inputs: &Inputs, cx: &mut Context<Self>) -> gpui::Div {
        let s = Theme::scaled;
        let has_logo = self.spec.brand.logo.is_some();
        let logo = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(s(8.0)))
            .child(
                Button::new("publish-logo")
                    .small()
                    .label(t(if has_logo {
                        "workbench.publish.logo_replace"
                    } else {
                        "workbench.publish.logo_choose"
                    }))
                    .on_click(cx.listener(|this, _, _, cx| this.choose_logo(cx))),
            )
            .when(has_logo, |row| {
                row.child(
                    Button::new("publish-logo-remove")
                        .ghost()
                        .small()
                        .label(t("workbench.publish.logo_remove"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.change(cx, |spec| spec.brand.logo = None);
                        })),
                )
            });
        div()
            .flex()
            .flex_col()
            .gap(px(s(6.0)))
            .child(Self::row(
                t("workbench.publish.title"),
                Input::new(&inputs.title),
            ))
            .child(Self::row(
                t("workbench.publish.layout"),
                self.render_layout(cx),
            ))
            .child(Self::row(
                t("workbench.publish.brand"),
                Input::new(&inputs.brand),
            ))
            .child(Self::row(
                t("workbench.publish.accent"),
                Input::new(&inputs.accent),
            ))
            .child(Self::row(t("workbench.publish.logo"), logo))
            .child(Self::row(
                t("workbench.publish.max_rows"),
                Input::new(&inputs.rows),
            ))
    }

    fn render_server(&self, inputs: &Inputs, source: &SharedSource) -> gpui::Div {
        let mut out = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(6.0)))
            .child(Self::heading(t("workbench.publish.server_title")))
            .child(Self::note(t("workbench.publish.server_note")));
        for (slot, label) in &source.slots {
            let label = match label.trim() {
                "" => t("workbench.publish.default_connection"),
                label => label.to_string(),
            };
            out = out.children(
                inputs
                    .slots
                    .get(slot)
                    .map(|input| Self::row(label, Input::new(input))),
            );
        }
        out.child(Self::row(
            t("workbench.publish.sites"),
            Input::new(&inputs.sites),
        ))
    }
}

/// Text from a file or a database in one line: the text shaper stops on a
/// line break.
fn one_line(text: &str) -> String {
    text.replace(['\r', '\n'], " ")
}

pub(super) fn cell_name(cell: &Cell) -> String {
    let first = cell.source.lines().find(|line| !line.trim().is_empty());
    match (&cell.name, first) {
        (Some(name), _) => one_line(name),
        (None, Some(line)) if cell.kind == CellKind::Markdown => line
            .trim_start_matches(['#', ' '])
            .chars()
            .take(60)
            .collect(),
        _ => cell.id.clone(),
    }
}

impl Render for PublishView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.inputs.is_none() {
            self.make_inputs(window, cx);
        }
        let s = Theme::scaled;
        let page = kit::page(
            "publish-page",
            t("workbench.publish.tab_title"),
            t("workbench.publish.about"),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(s(10.0)))
                .child(
                    Button::new("publish-open")
                        .label(t("workbench.publish.choose_notebook"))
                        .on_click(cx.listener(|this, _, _, cx| this.choose_notebook(cx))),
                )
                .children(
                    self.source
                        .ready()
                        .map(|source| Self::note(one_line(&source.path.display().to_string()))),
                ),
        )
        .children(self.problem.as_ref().map(|problem| {
            div()
                .text_color(Theme::error())
                .child(one_line(&say(problem)))
        }));
        let source = match &self.source {
            Load::Idle => return page,
            Load::Loading => return page.child(kit::loading()),
            Load::Error(error) => return page.child(kit::error_block(error)),
            Load::Ready(source) => Arc::clone(source),
        };
        let page = page.child(Self::row(
            t("workbench.publish.run"),
            self.render_runs(&source, cx),
        ));
        let (Some(inputs), false) = (&self.inputs, source.runs.is_empty()) else {
            return page;
        };
        let mut cells = div()
            .flex()
            .flex_col()
            .gap(px(s(10.0)))
            .child(Self::heading(t("workbench.publish.cells")));
        for (at, cell) in source.doc.cells.iter().enumerate() {
            if can_publish(&cell.kind) {
                cells = cells.child(self.render_cell(at, cell, &source, cx));
            }
        }
        page.child(self.render_settings(inputs, cx))
            .child(cells)
            .child(self.render_pickers(&source, cx))
            .child(self.render_server(inputs, &source))
            .child(Self::heading(t("workbench.publish.preview")))
            .child(self.render_preview())
            .child(self.render_actions(&source, cx))
    }
}
