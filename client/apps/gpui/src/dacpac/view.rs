//! The DACPAC window's layout.

use gpui::{
    AnyElement, App, Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, StatefulInteractiveElement as _, Styled as _, Window, div, prelude::FluentBuilder as _,
    px,
};
use gpui_component::Disableable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputState};
use gpui_component::select::Select;
use sqlly_services::dacpac::{MessageSeverity, PackageKind, PlanRisk, RiskKind, TargetMode};

use super::model::{self, Mode, ReviewedTarget, RowChoice, Switch};
use super::{DacpacDialog, JobKind, Page, PathField};
use crate::dialog::Dialog;
use crate::form_controls::{checkbox_row, field, labeled_row};
use crate::localization::{format, text};
use crate::segmented::segmented_control;
use crate::theme::Theme;

/// A plan can carry hundreds of warnings; the changes tab lists every object.
const MAX_RISKS: usize = 100;
const TABLE_ROW_HEIGHT: f32 = 26.0;
const TABLE_LIST_HEIGHT: f32 = 230.0;
const LOG_LINES_SHOWN: usize = 200;

fn s(value: f32) -> gpui::Pixels {
    px(Theme::scaled(value))
}

fn column() -> gpui::Div {
    div().flex().flex_col().gap(s(6.0)).min_w_0()
}

fn heading(key: &str) -> gpui::Div {
    div()
        .pt(s(8.0))
        .text_color(Theme::text_dim())
        .text_size(px(Theme::font_size_ratio(0.87)))
        .child(text(key))
}

fn paragraph(content: String) -> gpui::Div {
    div()
        .min_w_0()
        .whitespace_normal()
        .text_color(Theme::text())
        .child(content)
}

fn dim(content: String) -> gpui::Div {
    paragraph(content).text_color(Theme::text_dim())
}

/// A bordered block in a status color, for what must not be missed.
fn callout(color: gpui::Hsla) -> gpui::Div {
    column()
        .flex_none()
        .p(s(10.0))
        .border_1()
        .border_color(color)
        .rounded(s(6.0))
}

impl DacpacDialog {
    pub(super) fn apply_pending(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for (field, path) in std::mem::take(&mut self.pending_paths) {
            let input = match field {
                PathField::Output => &self.output_input,
                PathField::Package => &self.package_input,
                PathField::TargetPackage => &self.target_package_input,
                // Read straight into the form, never into an input.
                PathField::PublishProfile => continue,
            };
            input.update(cx, |state, cx| {
                state.set_value(path.display().to_string(), window, cx)
            });
            if field == PathField::Package && self.mode == Mode::ImportBacpac {
                self.suggest_import_name(&path, window, cx);
            }
        }
        if let Some(names) = self.pending_variables.take() {
            let mut known = std::mem::take(&mut self.variable_inputs);
            self.variable_inputs = names
                .into_iter()
                .map(
                    |name| match known.iter().position(|(candidate, _)| *candidate == name) {
                        Some(index) => known.swap_remove(index),
                        None => {
                            let value = self.deploy.variables.get(&name).cloned();
                            let input = gpui::AppContext::new(cx, |cx| {
                                let mut state = InputState::new(window, cx);
                                if let Some(value) = value {
                                    state.set_value(value, window, cx);
                                }
                                state
                            });
                            (name, input)
                        }
                    },
                )
                .collect();
        }
        if std::mem::take(&mut self.variables_dirty) {
            for (name, input) in &self.variable_inputs {
                let value = self.deploy.variables.get(name).cloned().unwrap_or_default();
                input.update(cx, |state, cx| state.set_value(value, window, cx));
            }
        }
        if let Some(name) = self.publish_profiles.pending_name.take() {
            self.publish_profiles
                .name_input
                .update(cx, |state, cx| state.set_value(name, window, cx));
        }
        if std::mem::take(&mut self.publish_profiles.dirty) {
            let labels = self.publish_profile_labels();
            let chosen = self
                .publish_profiles
                .chosen
                .as_ref()
                .and_then(|name| {
                    self.publish_profiles
                        .saved
                        .iter()
                        .position(|(saved, _)| saved == name)
                })
                .map_or(0, |index| index + 1);
            self.publish_profiles.select.update(cx, |state, cx| {
                state.set_items(labels, window, cx);
                state.set_selected_index(Some(gpui_component::IndexPath::new(chosen)), window, cx);
            });
        }
        if std::mem::take(&mut self.selects_dirty) {
            // "(this server)" follows the chosen connection.
            self.publish_profiles.dirty = true;
            let labels: Vec<String> = self
                .profiles
                .iter()
                .map(crate::schema_compare::profile_label)
                .collect();
            let profile = self.profile.map(gpui_component::IndexPath::new);
            self.profile_select.update(cx, |state, cx| {
                state.set_items(labels, window, cx);
                state.set_selected_index(profile, window, cx);
            });
            let database = self
                .database
                .as_ref()
                .and_then(|name| self.databases.iter().position(|other| other == name))
                .map(gpui_component::IndexPath::new);
            let databases = self.databases.clone();
            self.database_select.update(cx, |state, cx| {
                state.set_items(databases, window, cx);
                state.set_selected_index(database, window, cx);
            });
        }
    }

    /// Names the new database after the BACPAC while the name is empty or
    /// still the window's own earlier proposal.
    fn suggest_import_name(
        &mut self,
        path: &std::path::Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = self.new_database_input.read(cx).value().trim().to_string();
        let ours = self.suggested_import_name.as_deref() == Some(current.as_str());
        if !current.is_empty() && !ours {
            return;
        }
        let Some(name) = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().trim().to_string())
            .filter(|name| !name.is_empty())
        else {
            return;
        };
        self.new_database_input
            .update(cx, |state, cx| state.set_value(name.clone(), window, cx));
        self.suggested_import_name = Some(name);
    }

    /// No rows, every table's, or the chosen ones', with the table list.
    fn render_table_rows(&self, cx: &mut Context<Self>) -> AnyElement {
        let view = cx.entity().downgrade();
        let busy = self.is_busy();
        let choices: &[RowChoice] = if self.mode == Mode::Extract {
            &[RowChoice::None, RowChoice::All, RowChoice::Chosen]
        } else {
            &[RowChoice::All, RowChoice::Chosen]
        };
        let choice = self.row_choice();
        let body = column()
            .child(heading("explorer.dacpac.table_rows"))
            .child(div().flex().child(segmented_control(
                "dacpac-row-choice",
                choices.iter().map(|choice| (*choice, choice.label())),
                choice,
                move |choice, _, cx| {
                    if !busy {
                        view.update(cx, |this, cx| this.set_row_choice(choice, cx))
                            .ok();
                    }
                },
            )))
            .child(dim(text(match (self.mode, choice) {
                (Mode::Extract, RowChoice::None) => "explorer.dacpac.rows_none_hint",
                (Mode::Extract, _) => "explorer.dacpac.rows_dacpac_hint",
                _ => "explorer.dacpac.rows_bacpac_hint",
            })));
        if choice != RowChoice::Chosen {
            return body.into_any_element();
        }
        body.child(self.render_table_picker(cx)).into_any_element()
    }

    fn render_table_picker(&self, cx: &mut Context<Self>) -> AnyElement {
        let picker = &self.tables;
        let status = |key: &str| dim(text(key)).into_any_element();
        if self.database.as_deref().is_none_or(str::is_empty) {
            return status("explorer.dacpac.tables_need_database");
        }
        if picker.loading {
            return status("explorer.dacpac.tables_loading");
        }
        if let Some(error) = &picker.error {
            return div()
                .flex()
                .flex_row()
                .items_center()
                .gap(s(8.0))
                .child(
                    paragraph(format("explorer.dacpac.tables_failed", &[("error", error)]))
                        .text_color(Theme::error())
                        .flex_1(),
                )
                .child(
                    Button::new("dacpac-tables-retry")
                        .label(text("explorer.dacpac.tables_retry_button"))
                        .on_click(cx.listener(|this, _, _, cx| this.retry_tables(cx))),
                )
                .into_any_element();
        }
        if picker.tables.is_empty() {
            return status("explorer.dacpac.tables_empty");
        }
        let busy = self.is_busy();
        let filter = picker.filter_input.read(cx).value().to_string();
        let shown = std::rc::Rc::new(model::matching_tables(&picker.tables, &filter));
        let link = |id: &'static str, key: &str, choose: bool| {
            div()
                .id(id)
                .text_color(Theme::accent())
                .when(!busy, |el| {
                    el.cursor_pointer()
                        .hover(|style| style.underline())
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.choose_shown_tables(choose, cx)),
                        )
                })
                .child(text(key))
        };
        let toolbar = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(s(10.0))
            .child(
                field(Input::new(&picker.filter_input).disabled(busy))
                    .w(s(260.0))
                    .flex_none(),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_color(Theme::text_dim())
                    .child(model::chosen_summary(&picker.tables, &picker.chosen)),
            )
            .child(link(
                "dacpac-tables-choose-shown",
                "explorer.dacpac.tables_select_shown",
                true,
            ))
            .child(link(
                "dacpac-tables-clear",
                "explorer.dacpac.tables_clear",
                false,
            ));
        let list: AnyElement = if shown.is_empty() {
            status("explorer.dacpac.tables_no_match")
        } else {
            let rows = shown.clone();
            gpui::uniform_list(
                "dacpac-table-list",
                shown.len(),
                cx.processor(
                    move |this: &mut Self, range: std::ops::Range<usize>, _, cx| {
                        range
                            .filter_map(|position| {
                                let table = this.tables.tables.get(*rows.get(position)?)?;
                                let key = table.quoted();
                                let checked = this.tables.chosen.contains(&key);
                                Some(
                                    div()
                                        .h(s(TABLE_ROW_HEIGHT))
                                        .px(s(6.0))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(s(10.0))
                                        .child(
                                            div().flex_1().min_w_0().overflow_hidden().child(
                                                Checkbox::new(("dacpac-table", position))
                                                    .label(table.label())
                                                    .checked(checked)
                                                    .disabled(busy)
                                                    .on_click(cx.listener(
                                                        move |this, on: &bool, _, cx| {
                                                            this.toggle_table(key.clone(), *on, cx)
                                                        },
                                                    )),
                                            ),
                                        )
                                        .child(
                                            div()
                                                .flex_none()
                                                .text_color(Theme::text_dim())
                                                .text_size(px(Theme::font_size_ratio(0.87)))
                                                .child(table.size_text()),
                                        ),
                                )
                            })
                            .collect::<Vec<_>>()
                    },
                ),
            )
            .h(s(TABLE_LIST_HEIGHT))
            .into_any_element()
        };
        column()
            .child(toolbar)
            .child(
                div()
                    .border_1()
                    .border_color(Theme::border())
                    .rounded(s(4.0))
                    .p(s(2.0))
                    .child(list),
            )
            .into_any_element()
    }

    fn path_row(
        &self,
        label: &str,
        which: PathField,
        input: &Entity<InputState>,
        id: &'static str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let busy = self.is_busy();
        labeled_row(
            text(label),
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(s(6.0))
                .w(s(520.0))
                .child(
                    field(Input::new(input).disabled(busy))
                        .flex_1()
                        .min_w(px(0.0)),
                )
                .child(
                    Button::new(id)
                        .label(text("explorer.dacpac.choose_button"))
                        .disabled(busy)
                        .on_click(cx.listener(move |this, _, _, cx| this.choose_path(which, cx))),
                ),
        )
    }

    fn input_row(&self, label: String, input: &Entity<InputState>) -> AnyElement {
        labeled_row(
            label,
            field(Input::new(input).disabled(self.is_busy())).w(s(520.0)),
        )
    }

    fn server_row(&self) -> AnyElement {
        labeled_row(
            text("explorer.dacpac.server"),
            field(
                Select::new(&self.profile_select)
                    .w_full()
                    .disabled(self.is_busy()),
            )
            .w(s(520.0)),
        )
    }

    fn database_row(&self) -> AnyElement {
        let row = labeled_row(
            text("explorer.dacpac.database"),
            field(
                Select::new(&self.database_select)
                    .w_full()
                    .placeholder(text(if self.databases_loading {
                        "explorer.dacpac.databases_loading"
                    } else {
                        "explorer.dacpac.database_placeholder"
                    }))
                    .disabled(self.is_busy() || self.databases_loading),
            )
            .w(s(520.0)),
        );
        column()
            .gap(px(0.0))
            .child(row)
            .when_some(self.databases_error.clone(), |el, error| {
                el.child(
                    paragraph(format(
                        "explorer.dacpac.databases_failed",
                        &[("error", error)],
                    ))
                    .text_color(Theme::error()),
                )
            })
            .into_any_element()
    }

    /// Two columns of checkboxes.
    fn switches<T: 'static>(
        &self,
        switches: &'static [Switch<T>],
        read: fn(&Self) -> &T,
        write: fn(&mut Self) -> &mut T,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let busy = self.is_busy();
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .children(switches.iter().map(|switch| {
                div()
                    .w(gpui::relative(0.5))
                    .min_w(s(300.0))
                    .child(checkbox_row(
                        Checkbox::new(switch.id)
                            .label(text(switch.label))
                            .checked((switch.get)(read(self)))
                            .disabled(busy)
                            .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                (switch.set)(write(this), *checked);
                                cx.notify();
                            })),
                    ))
            }))
            .into_any_element()
    }

    fn render_form(&self, cx: &mut Context<Self>) -> AnyElement {
        let body = column().child(dim(self.mode.description()));
        match self.mode {
            Mode::Extract => body
                .child(self.server_row())
                .child(self.database_row())
                .child(self.path_row(
                    "explorer.dacpac.output_file",
                    PathField::Output,
                    &self.output_input,
                    "dacpac-choose-output",
                    cx,
                ))
                .child(self.input_row(text("explorer.dacpac.version"), &self.version_input))
                .child(self.input_row(text("explorer.dacpac.description"), &self.description_input))
                .child(heading("explorer.dacpac.options"))
                .child(self.switches(
                    model::EXTRACT_SWITCHES,
                    |this| &this.extract,
                    |this| &mut this.extract,
                    cx,
                ))
                .child(self.render_table_rows(cx)),
            Mode::ExportBacpac => body
                .child(self.server_row())
                .child(self.database_row())
                .child(self.path_row(
                    "explorer.dacpac.output_file",
                    PathField::Output,
                    &self.output_input,
                    "dacpac-choose-output",
                    cx,
                ))
                .child(self.render_table_rows(cx))
                .child(heading("explorer.dacpac.options"))
                .child(checkbox_row(
                    Checkbox::new("dacpac-bacpac-verify")
                        .label(text("explorer.dacpac.option_verify"))
                        .checked(self.bacpac_verify)
                        .disabled(self.is_busy())
                        .on_click(cx.listener(|this, checked: &bool, _, cx| {
                            this.bacpac_verify = *checked;
                            cx.notify();
                        })),
                ))
                .child(
                    paragraph(text("explorer.dacpac.export_consistency"))
                        .text_color(Theme::warning()),
                ),
            Mode::ImportBacpac => body
                .child(self.path_row(
                    "explorer.dacpac.bacpac_file",
                    PathField::Package,
                    &self.package_input,
                    "dacpac-choose-package",
                    cx,
                ))
                .child(self.server_row())
                .child(self.input_row(
                    text("explorer.dacpac.new_database"),
                    &self.new_database_input,
                ))
                .map(|el| {
                    let name = self.new_database_input.read(cx).value().trim().to_string();
                    if !name.is_empty() && self.database_name_taken(&name) {
                        el.child(
                            paragraph(format(
                                "explorer.dacpac.import_name_taken",
                                &[("database", name)],
                            ))
                            .text_color(Theme::warning()),
                        )
                    } else {
                        el.child(dim(text("explorer.dacpac.import_new_only")))
                    }
                })
                .child(heading("explorer.dacpac.options"))
                .child(checkbox_row(
                    Checkbox::new("dacpac-import-indexes")
                        .label(text("explorer.dacpac.option_disable_indexes"))
                        .checked(self.import_options.disable_indexes_while_loading)
                        .disabled(self.is_busy())
                        .on_click(cx.listener(|this, checked: &bool, _, cx| {
                            this.import_options.disable_indexes_while_loading = *checked;
                            cx.notify();
                        })),
                )),
            Mode::Publish => {
                let view = cx.entity().downgrade();
                let busy = self.is_busy();
                body.child(self.render_publish_profiles(cx))
                    .child(self.path_row(
                        "explorer.dacpac.package_file",
                        PathField::Package,
                        &self.package_input,
                        "dacpac-choose-package",
                        cx,
                    ))
                    .child(self.server_row())
                    .child(labeled_row(
                        text("explorer.dacpac.publish_to"),
                        div().w(s(520.0)).flex().child(segmented_control(
                            "dacpac-target-mode",
                            [
                                (
                                    TargetMode::UpdateExisting,
                                    text("explorer.dacpac.target_existing"),
                                ),
                                (TargetMode::CreateNew, text("explorer.dacpac.target_new")),
                            ],
                            self.target_mode,
                            move |mode, _, cx| {
                                view.update(cx, |this, cx| {
                                    if !busy {
                                        this.target_mode = mode;
                                        this.notice = None;
                                        cx.notify();
                                    }
                                })
                                .ok();
                            },
                        )),
                    ))
                    .child(match self.target_mode {
                        TargetMode::UpdateExisting => self.database_row(),
                        TargetMode::CreateNew => self.input_row(
                            text("explorer.dacpac.new_database"),
                            &self.new_database_input,
                        ),
                    })
                    .children(self.render_variables())
                    .child(heading("explorer.dacpac.options"))
                    .child(self.deploy_switches(model::DEPLOY_SWITCHES, cx))
                    .child(heading("explorer.dacpac.ignore"))
                    .child(self.deploy_switches(model::IGNORE_SWITCHES, cx))
            }
            Mode::Compare => {
                let view = cx.entity().downgrade();
                let busy = self.is_busy();
                let body = body
                    .child(self.render_publish_profiles(cx))
                    .child(self.path_row(
                        "explorer.dacpac.source_package",
                        PathField::Package,
                        &self.package_input,
                        "dacpac-choose-package",
                        cx,
                    ))
                    .child(labeled_row(
                        text("explorer.dacpac.compare_with"),
                        div().w(s(520.0)).flex().child(segmented_control(
                            "dacpac-compare-with",
                            [
                                (false, text("explorer.dacpac.with_database")),
                                (true, text("explorer.dacpac.with_package")),
                            ],
                            self.compare_with_package,
                            move |package, _, cx| {
                                view.update(cx, |this, cx| {
                                    if !busy {
                                        this.compare_with_package = package;
                                        this.notice = None;
                                        cx.notify();
                                    }
                                })
                                .ok();
                            },
                        )),
                    ));
                let body = if self.compare_with_package {
                    body.child(self.path_row(
                        "explorer.dacpac.target_package",
                        PathField::TargetPackage,
                        &self.target_package_input,
                        "dacpac-choose-target-package",
                        cx,
                    ))
                } else {
                    body.child(self.server_row()).child(self.database_row())
                };
                // The script made from the differences, and its publish, use
                // these: they must be visible here too.
                body.children(self.render_variables())
                    .child(heading("explorer.dacpac.options"))
                    .child(self.deploy_switches(model::DEPLOY_SWITCHES, cx))
                    .child(heading("explorer.dacpac.ignore"))
                    .child(self.deploy_switches(model::IGNORE_SWITCHES, cx))
            }
            Mode::Inspect => body.child(self.path_row(
                "explorer.dacpac.package_file",
                PathField::Package,
                &self.package_input,
                "dacpac-choose-package",
                cx,
            )),
        }
        .into_any_element()
    }

    /// Choose, open, save and delete publish profiles.
    fn render_publish_profiles(&self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.is_busy();
        let profiles = &self.publish_profiles;
        let delete_armed = profiles.delete_armed.is_some();
        let replace_armed = profiles.replace_armed.is_some();
        column()
            .child(labeled_row(
                text("explorer.dacpac.profile"),
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(s(6.0))
                    .w(s(520.0))
                    .child(
                        field(Select::new(&profiles.select).w_full().disabled(busy))
                            .flex_1()
                            .min_w(px(0.0)),
                    )
                    .child(
                        Button::new("dacpac-profile-open")
                            .label(text("explorer.dacpac.profile_open_button"))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.choose_path(PathField::PublishProfile, cx)
                            })),
                    ),
            ))
            .child(labeled_row(
                text("explorer.dacpac.profile_name"),
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(s(6.0))
                    .w(s(520.0))
                    .child(
                        field(Input::new(&profiles.name_input).disabled(busy))
                            .flex_1()
                            .min_w(px(0.0)),
                    )
                    .child({
                        let button = Button::new("dacpac-profile-save")
                            .label(text(if replace_armed {
                                "explorer.dacpac.profile_replace_button"
                            } else {
                                "explorer.dacpac.profile_save_button"
                            }))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.save_publish_profile(cx)));
                        if replace_armed {
                            button.danger()
                        } else {
                            button
                        }
                    })
                    .child({
                        let button = Button::new("dacpac-profile-delete")
                            .label(text(if delete_armed {
                                "explorer.dacpac.profile_delete_confirm_button"
                            } else {
                                "explorer.dacpac.profile_delete_button"
                            }))
                            .disabled(busy || profiles.chosen.is_none())
                            .on_click(
                                cx.listener(|this, _, _, cx| this.delete_publish_profile(cx)),
                            );
                        if delete_armed {
                            button.danger()
                        } else {
                            button
                        }
                    }),
            ))
            .children(
                profiles
                    .notes
                    .iter()
                    .map(|note| paragraph(note.clone()).text_color(Theme::warning())),
            )
            .into_any_element()
    }

    fn deploy_switches(
        &self,
        switches: &'static [Switch<sqlly_services::dacpac::DeployOptions>],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.switches(switches, |this| &this.deploy, |this| &mut this.deploy, cx)
    }

    fn render_variables(&self) -> Option<AnyElement> {
        (!self.variable_inputs.is_empty()).then(|| {
            column()
                .child(heading("explorer.dacpac.variables"))
                .children(
                    self.variable_inputs
                        .iter()
                        // The package's own name for the variable.
                        .map(|(name, input)| self.input_row(name.clone(), input)),
                )
                .into_any_element()
        })
    }

    fn render_package(&self) -> AnyElement {
        let Some((path, info, _)) = &self.package else {
            return div().into_any_element();
        };
        let fact = |key: &str, value: String| {
            div()
                .flex()
                .flex_row()
                .gap(s(12.0))
                .child(
                    div()
                        .w(s(180.0))
                        .flex_none()
                        .text_color(Theme::text_dim())
                        .child(text(key)),
                )
                .child(paragraph(value).flex_1())
        };
        let yes_no = |yes: bool| {
            text(if yes {
                "explorer.dacpac.yes"
            } else {
                "explorer.dacpac.no"
            })
        };
        column()
            .size_full()
            .child(fact(
                "explorer.dacpac.fact_file",
                super::setup::display_path(path),
            ))
            .child(fact(
                "explorer.dacpac.fact_kind",
                text(match info.kind {
                    PackageKind::Dacpac => "explorer.dacpac.kind_dacpac",
                    PackageKind::Bacpac => "explorer.dacpac.kind_bacpac",
                }),
            ))
            .child(fact(
                "explorer.dacpac.fact_name",
                std::format!("{} {}", info.name, info.version),
            ))
            .when_some(
                info.description.clone().filter(|text| !text.is_empty()),
                |el, description| el.child(fact("explorer.dacpac.description", description)),
            )
            .child(fact(
                "explorer.dacpac.fact_platform",
                match info.compatibility_level {
                    Some(level) => std::format!("{} ({level})", info.target_platform),
                    None => info.target_platform.clone(),
                },
            ))
            .when_some(info.collation.clone(), |el, collation| {
                el.child(fact("explorer.dacpac.fact_collation", collation))
            })
            .child(fact(
                "explorer.dacpac.fact_checksum",
                yes_no(info.checksum_verified),
            ))
            .child(fact(
                "explorer.dacpac.fact_scripts",
                yes_no(info.has_pre_deploy_script || info.has_post_deploy_script),
            ))
            .when(info.kind == PackageKind::Bacpac, |el| {
                el.child(fact(
                    "explorer.dacpac.fact_rows",
                    match info.row_count {
                        Some(rows) => format(
                            "explorer.dacpac.rows_in_tables",
                            &[
                                ("rows", rows.to_string()),
                                ("tables", info.data.len().to_string()),
                            ],
                        ),
                        None => format(
                            "explorer.dacpac.tables_with_rows",
                            &[("tables", info.data.len().to_string())],
                        ),
                    },
                ))
            })
            .when(
                info.kind == PackageKind::Dacpac && info.contains_table_data,
                |el| {
                    el.child(
                        paragraph(text("explorer.dacpac.contains_data"))
                            .text_color(Theme::warning()),
                    )
                },
            )
            .when(!info.variables.is_empty(), |el| {
                el.child(fact("explorer.dacpac.variables", info.variables.join(", ")))
            })
            .child(fact(
                "explorer.dacpac.fact_objects",
                model::object_counts(info),
            ))
            .child(self.grid_area(self.grid.as_ref()))
            .into_any_element()
    }

    fn grid_area(&self, grid: Option<&Entity<sqlly_datatable::SqllyDataTable>>) -> gpui::Div {
        div()
            .flex_1()
            .min_h(s(120.0))
            .children(grid.map(|grid| div().size_full().child(grid.clone())))
    }

    fn render_differences(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(result) = &self.comparison else {
            return div().into_any_element();
        };
        if result.equal {
            return paragraph(text("explorer.dacpac.no_differences")).into_any_element();
        }
        let [added, changed, deleted] = model::difference_counts(result).map(|n| n.to_string());
        let summary = format(
            "explorer.dacpac.difference_summary",
            &[("add", added), ("change", changed), ("delete", deleted)],
        );
        let row = self
            .grid
            .as_ref()
            .and_then(|grid| crate::tool_dialog::selected_source_row(grid, cx));
        if row != self.definition_row {
            self.definition_row = row;
            self.definition_grid = row
                .and_then(|row| result.differences.get(row))
                .filter(|d| d.source_script.is_some() || d.target_script.is_some())
                .and_then(|difference| {
                    crate::schema_compare::build_definition_diff_grid(
                        difference.target_script.as_deref().unwrap_or_default(),
                        difference.source_script.as_deref().unwrap_or_default(),
                        cx,
                    )
                });
        }
        let drops = self.compared_with.drop_objects_not_in_source;
        let applied = result
            .differences
            .iter()
            .filter(|d| model::is_applied(d, &self.excluded, drops))
            .count();
        let deletions_off = !drops
            && result
                .differences
                .iter()
                .any(|d| d.action == sqlly_services::dacpac::DifferenceAction::Delete);
        column()
            .size_full()
            .child(paragraph(summary))
            .child(dim(text("explorer.dacpac.difference_hint")))
            .child(paragraph(format(
                "explorer.dacpac.chosen_summary",
                &[
                    ("applied", applied.to_string()),
                    ("total", result.differences.len().to_string()),
                ],
            )))
            .when(deletions_off, |el| {
                el.child(dim(text("explorer.dacpac.deletions_off")))
            })
            .child(self.grid_area(self.grid.as_ref()))
            .when_some(self.definition_grid.clone(), |el, grid| {
                el.child(div().h(s(220.0)).flex_none().child(grid))
            })
            .into_any_element()
    }

    fn render_risks<'a>(&self, risks: impl Iterator<Item = &'a PlanRisk>) -> Vec<AnyElement> {
        let risks: Vec<&PlanRisk> = risks.collect();
        let hidden = risks.len().saturating_sub(MAX_RISKS);
        let mut rows: Vec<AnyElement> = risks
            .iter()
            .take(MAX_RISKS)
            .map(|risk| {
                paragraph(std::format!("• {}", model::risk_text(risk)))
                    .text_color(match risk.kind {
                        RiskKind::DataLoss | RiskKind::Drop => Theme::error(),
                        RiskKind::Rebuild | RiskKind::Warning => Theme::text(),
                    })
                    .into_any_element()
            })
            .collect();
        if hidden > 0 {
            rows.push(
                dim(format("explorer.dacpac.more_risks", &[("count", hidden)])).into_any_element(),
            );
        }
        rows
    }

    fn render_target(&self) -> AnyElement {
        let Some(reviewed) = &self.reviewed else {
            return div().into_any_element();
        };
        let package = model::file_name(&reviewed.package);
        paragraph(match &reviewed.target {
            ReviewedTarget::Database {
                profile,
                database,
                mode,
            } => format(
                match mode {
                    TargetMode::CreateNew => "explorer.dacpac.plan_new",
                    TargetMode::UpdateExisting => "explorer.dacpac.plan_update",
                },
                &[
                    ("package", package),
                    ("database", database.clone()),
                    ("server", crate::schema_compare::profile_label(profile)),
                ],
            ),
            ReviewedTarget::Package(path) => format(
                "explorer.dacpac.plan_packages",
                &[("package", package), ("target", model::file_name(path))],
            ),
        })
        .into_any_element()
    }

    fn render_plan(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(reviewed) = &self.reviewed else {
            return div().into_any_element();
        };
        let plan = &reviewed.plan;
        let body = column().size_full().child(self.render_target());
        if plan.is_empty() {
            return body
                .child(paragraph(text(match &reviewed.target {
                    ReviewedTarget::Database {
                        mode: TargetMode::CreateNew,
                        ..
                    } => "explorer.dacpac.plan_empty_new",
                    _ => "explorer.dacpac.plan_empty",
                })))
                .into_any_element();
        }
        if plan.is_blocked() {
            return body
                .child(
                    callout(Theme::error())
                        .id("dacpac-conflicts")
                        .max_h(s(320.0))
                        .overflow_y_scroll()
                        .child(paragraph(text("explorer.dacpac.conflicts")))
                        .children(
                            model::conflict_lines(plan, self.comparison.as_ref())
                                .into_iter()
                                .map(|line| paragraph(std::format!("• {line}"))),
                        ),
                )
                .into_any_element();
        }
        let view = cx.entity().downgrade();
        body.when(plan.partial, |el| {
            el.child(
                paragraph(format(
                    "explorer.dacpac.partial_plan",
                    &[(
                        "count",
                        reviewed.excluded.as_ref().map_or(0, Vec::len).to_string(),
                    )],
                ))
                .text_color(Theme::warning()),
            )
        })
        .when(!plan.risks.is_empty(), |el| {
            let destructive = plan.is_destructive();
            el.child(
                callout(if destructive {
                    Theme::error()
                } else {
                    Theme::warning()
                })
                .id("dacpac-risks")
                .max_h(s(170.0))
                .overflow_y_scroll()
                .child(paragraph(text(if destructive {
                    "explorer.dacpac.risks_destructive"
                } else {
                    "explorer.dacpac.risks_other"
                })))
                .children(self.render_risks(plan.risks.iter())),
            )
        })
        .when(plan.runs_custom_scripts, |el| {
            el.child(paragraph(text("explorer.dacpac.custom_scripts")).text_color(Theme::warning()))
        })
        .child(div().flex().child(segmented_control(
            "dacpac-plan-view",
            [
                (false, text("explorer.dacpac.view_changes")),
                (true, text("explorer.dacpac.view_script")),
            ],
            self.show_script,
            move |script, _, cx| {
                view.update(cx, |this, cx| {
                    this.show_script = script;
                    cx.notify();
                })
                .ok();
            },
        )))
        .map(|el| {
            if self.show_script {
                el.child(dim(text("explorer.dacpac.sqlcmd_note")))
                    .child(self.render_script())
            } else {
                el.child(self.grid_area(self.grid.as_ref()))
            }
        })
        .into_any_element()
    }

    fn render_script(&self) -> AnyElement {
        let lines = self.script_lines.clone();
        let widest = (0..lines.len())
            .max_by_key(|index| lines[*index].len())
            .unwrap_or_default();
        div()
            .flex_1()
            .min_h(s(120.0))
            .border_1()
            .border_color(Theme::border())
            .child(
                gpui::uniform_list("dacpac-script", lines.len(), move |range, _, _| {
                    range
                        .map(|index| {
                            div()
                                .px(s(8.0))
                                .whitespace_nowrap()
                                .text_color(Theme::text())
                                .child(lines[index].clone())
                        })
                        .collect::<Vec<_>>()
                })
                .with_horizontal_sizing_behavior(gpui::ListHorizontalSizingBehavior::Unconstrained)
                .with_width_from_item(Some(widest))
                .size_full()
                .font_family(Theme::editor_font_family()),
            )
            .into_any_element()
    }

    fn render_confirm(&self) -> AnyElement {
        if matches!(self.mode, Mode::Extract | Mode::ExportBacpac) {
            return paragraph(format(
                "explorer.dacpac.confirm_replace",
                &[("file", super::setup::display_path(&self.output_in_question))],
            ))
            .into_any_element();
        }
        let Some(reviewed) = &self.reviewed else {
            return div().into_any_element();
        };
        let body = column().child(self.render_target());
        match reviewed.name_to_type() {
            Some(name) => body
                .child(
                    callout(Theme::error())
                        .child(paragraph(text("explorer.dacpac.confirm_destructive")))
                        .children(self.render_risks(reviewed.plan.destructive_risks())),
                )
                .child(self.input_row(
                    format("explorer.dacpac.confirm_type_name", &[("database", name)]),
                    &self.confirm_input,
                )),
            None => body.child(paragraph(text(match &reviewed.target {
                ReviewedTarget::Database {
                    mode: TargetMode::CreateNew,
                    ..
                } => "explorer.dacpac.confirm_create",
                _ => "explorer.dacpac.confirm_update",
            }))),
        }
        .into_any_element()
    }

    fn render_published(&self) -> AnyElement {
        if let Some(imported) = self
            .imported
            .as_ref()
            .filter(|_| self.mode == Mode::ImportBacpac)
        {
            return column()
                .child(
                    paragraph(format(
                        "explorer.dacpac.done_import",
                        &[
                            ("database", imported.database.clone()),
                            ("tables", imported.tables.len().to_string()),
                        ],
                    ))
                    .text_color(Theme::success()),
                )
                .children(self.render_log())
                .into_any_element();
        }
        let Some(result) = &self.published else {
            return div().into_any_element();
        };
        column()
            .child(
                paragraph(text(if result.created_database {
                    "explorer.dacpac.done_new"
                } else {
                    "explorer.dacpac.done_update"
                }))
                .text_color(Theme::success()),
            )
            .child(dim(format(
                "explorer.dacpac.done_count",
                &[("count", result.plan.operations.len())],
            )))
            .children(self.render_log())
            .into_any_element()
    }

    fn render_log(&self) -> Option<AnyElement> {
        let log = self.log.lock().ok()?;
        if log.lines.is_empty() {
            return None;
        }
        let first = log.lines.len().saturating_sub(LOG_LINES_SHOWN);
        // Newest first, so the line being waited for needs no scrolling.
        Some(
            div()
                .id("dacpac-log")
                .flex()
                .flex_col()
                .max_h(s(170.0))
                .overflow_y_scroll()
                .text_size(px(Theme::font_size_ratio(0.87)))
                .children(log.lines.range(first..).rev().map(|(severity, line)| {
                    paragraph(line.clone()).text_color(match severity {
                        MessageSeverity::Info => Theme::text_dim(),
                        MessageSeverity::Warning => Theme::warning(),
                        MessageSeverity::Error => Theme::error(),
                    })
                }))
                .into_any_element(),
        )
    }

    fn render_job(&self) -> Option<AnyElement> {
        let job = self.job.as_ref()?;
        let title = text(if self.is_cancelling() {
            "explorer.dacpac.cancelling"
        } else {
            match job.kind {
                JobKind::Extract => "explorer.dacpac.running_extract",
                JobKind::Inspect => "explorer.dacpac.running_inspect",
                JobKind::Compare => "explorer.dacpac.running_compare",
                JobKind::Plan => "explorer.dacpac.running_plan",
                JobKind::Publish => "explorer.dacpac.running_publish",
                JobKind::ExportBacpac => "explorer.dacpac.running_export",
                JobKind::ImportBacpac => "explorer.dacpac.running_import",
            }
        });
        let phase = self
            .log
            .lock()
            .map(|log| log.phase.clone())
            .unwrap_or_default();
        Some(
            callout(Theme::accent())
                .child(paragraph(title))
                .when(!phase.is_empty(), |el| el.child(dim(phase)))
                .children(self.render_log())
                .into_any_element(),
        )
    }

    fn render_notice(&self) -> Option<AnyElement> {
        let notice = self.notice.as_ref()?;
        Some(
            callout(Theme::error())
                .id("dacpac-notice")
                .max_h(s(200.0))
                .overflow_y_scroll()
                .child(paragraph(notice.text.clone()))
                .children(notice.details.iter().map(|line| dim(line.clone())))
                .into_any_element(),
        )
    }

    /// The buttons that move the work forward; Close is added by the caller.
    fn footer(&self, cx: &mut Context<Self>) -> Vec<Button> {
        if self.is_busy() {
            return vec![
                Button::new("dacpac-cancel")
                    .label(text("explorer.dacpac.cancel_button"))
                    .disabled(self.is_cancelling())
                    .on_click(cx.listener(|this, _, _, cx| this.cancel(cx))),
            ];
        }
        let back = |to: Page, cx: &mut Context<Self>| {
            Button::new("dacpac-back")
                .label(text("explorer.dacpac.back_button"))
                .on_click(cx.listener(move |this, _, _, cx| this.go_back(to, cx)))
        };
        let unavailable = self.service.is_err();
        if self.needs_setup() && self.page == Page::Form {
            // The prompt carries its own buttons.
            return Vec::new();
        }
        match self.page {
            Page::Form => {
                let (label, run): (_, fn(&mut Self, &mut Context<Self>)) = match self.mode {
                    Mode::Extract => ("explorer.dacpac.extract_button", Self::run_extract),
                    Mode::Publish => ("explorer.dacpac.review_button", Self::run_plan),
                    Mode::Compare => ("explorer.dacpac.compare_button", Self::run_compare),
                    Mode::Inspect => ("explorer.dacpac.inspect_button", Self::run_inspect),
                    Mode::ExportBacpac => {
                        ("explorer.dacpac.export_button", Self::run_export_bacpac)
                    }
                    Mode::ImportBacpac => {
                        ("explorer.dacpac.import_button", Self::run_import_bacpac)
                    }
                };
                let mut buttons = Vec::new();
                if matches!(self.mode, Mode::Publish | Mode::ImportBacpac) {
                    buttons.push(
                        Button::new("dacpac-check")
                            .label(text("explorer.dacpac.inspect_button"))
                            .disabled(unavailable)
                            .on_click(cx.listener(|this, _, _, cx| this.run_inspect(cx))),
                    );
                }
                buttons.push(
                    Button::new("dacpac-run")
                        .primary()
                        .label(text(label))
                        .disabled(unavailable)
                        .on_click(cx.listener(move |this, _, _, cx| run(this, cx))),
                );
                buttons
            }
            Page::Package => {
                let mut buttons = vec![back(Page::Form, cx)];
                if let Some((path, _, true)) = &self.package {
                    let path = path.clone();
                    buttons.push(
                        Button::new("dacpac-reveal")
                            .label(text("explorer.dacpac.reveal_button"))
                            .on_click(move |_, _, _| crate::reveal_path::reveal_file(&path)),
                    );
                }
                let bacpac = self
                    .package
                    .as_ref()
                    .is_some_and(|(_, info, _)| info.kind == PackageKind::Bacpac);
                let next: &[(&'static str, &'static str, Mode)] = if bacpac {
                    &[(
                        "dacpac-use-import",
                        "explorer.dacpac.use_import_button",
                        Mode::ImportBacpac,
                    )]
                } else {
                    &[
                        (
                            "dacpac-use-compare",
                            "explorer.dacpac.use_compare_button",
                            Mode::Compare,
                        ),
                        (
                            "dacpac-use-publish",
                            "explorer.dacpac.use_publish_button",
                            Mode::Publish,
                        ),
                    ]
                };
                for &(id, label, mode) in next {
                    buttons.push(
                        Button::new(id).label(text(label)).on_click(
                            cx.listener(move |this, _, _, cx| this.use_package(mode, cx)),
                        ),
                    );
                }
                buttons
            }
            Page::Differences => {
                let mut buttons = vec![back(Page::Form, cx)];
                if self.comparison.as_ref().is_some_and(|result| !result.equal) {
                    buttons.push(
                        Button::new("dacpac-include-all")
                            .label(text("explorer.dacpac.include_all_button"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.include_every_difference(true, cx)
                            })),
                    );
                    buttons.push(
                        Button::new("dacpac-exclude-all")
                            .label(text("explorer.dacpac.exclude_all_button"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.include_every_difference(false, cx)
                            })),
                    );
                    buttons.push(
                        Button::new("dacpac-toggle-selected")
                            .label(text("explorer.dacpac.toggle_button"))
                            .on_click(
                                cx.listener(|this, _, _, cx| this.toggle_selected_differences(cx)),
                            ),
                    );
                    buttons.push(
                        Button::new("dacpac-create-script")
                            .primary()
                            .label(text("explorer.dacpac.create_script_button"))
                            .on_click(cx.listener(|this, _, _, cx| this.run_plan(cx))),
                    );
                }
                buttons
            }
            Page::Plan
                if self
                    .reviewed
                    .as_ref()
                    .is_some_and(|reviewed| reviewed.plan.is_blocked()) =>
            {
                vec![
                    back(Page::Differences, cx),
                    Button::new("dacpac-keep-needed")
                        .primary()
                        .label(text("explorer.dacpac.keep_needed_button"))
                        .on_click(cx.listener(|this, _, _, cx| this.keep_needed_changes(cx))),
                ]
            }
            Page::Plan => {
                let from_differences = self.mode == Mode::Compare && self.comparison.is_some();
                let mut buttons = vec![
                    back(
                        if from_differences {
                            Page::Differences
                        } else {
                            Page::Form
                        },
                        cx,
                    ),
                    Button::new("dacpac-copy")
                        .label(text("explorer.dacpac.copy_button"))
                        .on_click(cx.listener(|this, _, _, cx| this.copy_script(cx))),
                    Button::new("dacpac-save")
                        .label(text("explorer.dacpac.save_button"))
                        .on_click(cx.listener(|this, _, _, cx| this.save_script(cx))),
                ];
                if let Some(reviewed) = self.reviewed.as_ref().filter(|r| r.can_publish()) {
                    let button = Button::new("dacpac-publish")
                        .label(text("explorer.dacpac.publish_button"))
                        .on_click(
                            cx.listener(|this, _, window, cx| this.ask_to_publish(window, cx)),
                        );
                    buttons.push(if reviewed.name_to_type().is_some() {
                        button.danger()
                    } else {
                        button.primary()
                    });
                }
                buttons
            }
            Page::Confirm if matches!(self.mode, Mode::Extract | Mode::ExportBacpac) => vec![
                back(Page::Form, cx),
                Button::new("dacpac-replace")
                    .danger()
                    .label(text("explorer.dacpac.replace_button"))
                    .on_click(cx.listener(|this, _, _, cx| this.replace_and_extract(cx))),
            ],
            Page::Confirm => {
                let button = Button::new("dacpac-publish-now")
                    .label(text("explorer.dacpac.publish_now_button"))
                    .disabled(!self.is_publish_confirmed(cx))
                    .on_click(cx.listener(|this, _, _, cx| this.run_publish(cx)));
                let destructive = self
                    .reviewed
                    .as_ref()
                    .is_some_and(|reviewed| reviewed.name_to_type().is_some());
                vec![
                    back(Page::Plan, cx),
                    if destructive {
                        button.danger()
                    } else {
                        button.primary()
                    },
                ]
            }
            Page::Published => vec![back(Page::Form, cx)],
        }
    }

    /// The first-run prompt: what SQLLY would download, from where, and the
    /// licence terms the user accepts by saying yes.
    fn render_setup(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(status) = &self.setup_status else {
            return div().into_any_element();
        };
        let bullet = |line: String| {
            div()
                .flex()
                .gap(s(6.0))
                .min_w_0()
                .child(div().flex_none().text_color(Theme::text_dim()).child("•"))
                .child(paragraph(line))
        };
        let link = |id: &'static str, key: &str, url: &'static str| {
            Button::new(id)
                .outline()
                .icon(gpui_component::Icon::new(
                    gpui_component::IconName::ExternalLink,
                ))
                .label(text(key))
                .on_click(move |_, _, cx: &mut App| cx.open_url(url))
        };
        let installing = self.install.as_ref();
        let mut panel = callout(Theme::accent())
            .gap(s(10.0))
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(1.15)))
                    .child(text("explorer.dacpac.setup.title")),
            )
            .child(paragraph(text("explorer.dacpac.setup.why")))
            .child(
                column().children(
                    super::setup::component_lines(status)
                        .into_iter()
                        .map(bullet),
                ),
            )
            .child(dim(format(
                "explorer.dacpac.setup.where",
                &[("path", &super::setup::display_path(&status.folder))],
            )));
        if let Some(run) = installing {
            let line = if run.is_cancelling() {
                text("explorer.dacpac.cancelling")
            } else {
                run.describe()
            };
            // The footer's Cancel stops the download, as it does any job.
            panel = panel.child(paragraph(line));
        } else {
            panel = panel
                .child(dim(text("explorer.dacpac.setup.terms")))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap(s(4.0))
                        .child(link(
                            "dacpac-setup-dacfx-terms",
                            "explorer.dacpac.setup.dacfx_terms",
                            super::setup::DACFX_LICENSE_URL,
                        ))
                        .child(link(
                            "dacpac-setup-dotnet-terms",
                            "explorer.dacpac.setup.dotnet_terms",
                            super::setup::DOTNET_LICENSE_URL,
                        )),
                )
                .child(
                    div()
                        .flex()
                        .items_start()
                        .gap(s(10.0))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .items_center()
                                .gap(s(4.0))
                                .child(
                                    Button::new("dacpac-setup-install")
                                        .primary()
                                        .label(text("explorer.dacpac.setup.install_button"))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.install_components(cx)
                                        })),
                                )
                                .child(
                                    div()
                                        .italic()
                                        .text_size(px(Theme::font_size_ratio(0.85)))
                                        .text_color(Theme::text_dim())
                                        .child(text("explorer.dacpac.setup.loophole")),
                                ),
                        )
                        .child(
                            Button::new("dacpac-setup-settings")
                                .outline()
                                .label(text("explorer.dacpac.setup.settings_button"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_dacpac_settings(window, cx)
                                })),
                        ),
                );
        }
        column().child(panel).into_any_element()
    }

    fn render_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if self.needs_setup() && self.page == Page::Form {
            return self.render_setup(cx);
        }
        match self.page {
            Page::Form => self.render_form(cx),
            Page::Package => self.render_package(),
            Page::Differences => self.render_differences(cx),
            Page::Plan => self.render_plan(cx),
            Page::Confirm => self.render_confirm(),
            Page::Published => self.render_published(),
        }
    }
}

impl Render for DacpacDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.apply_pending(window, cx);
        let view = cx.entity().downgrade();
        let page = self.render_page(cx);
        // Grids and the script bring their own scrolling and need a height.
        let fills = matches!(self.page, Page::Package | Page::Differences | Page::Plan);
        let content = div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .id("dacpac-page")
            .map(|el| {
                if fills {
                    el.overflow_hidden()
                } else {
                    el.overflow_y_scroll()
                }
            })
            .child(page);
        let body = div()
            .size_full()
            .flex()
            .flex_col()
            .gap(s(10.0))
            .px(s(18.0))
            .py(s(10.0))
            .text_color(Theme::text())
            .child(div().flex().flex_none().child(segmented_control(
                "dacpac-mode",
                Mode::ALL.map(|mode| (mode, mode.label())),
                self.mode,
                move |mode, _, cx: &mut App| {
                    view.update(cx, |this, cx| this.set_mode(mode, cx)).ok();
                },
            )))
            .children(self.render_notice())
            .child(content)
            .children(self.render_job());

        let busy = self.is_busy();
        let focus_handle = self.focus_handle.clone();
        let mut dialog = Dialog::new("dacpac", |this: &mut Self| &mut this.frame)
            .title(text("explorer.dacpac.title"))
            .track_focus(&focus_handle)
            .bare_body()
            // A long publish must not keep the user from the rest of the app.
            .is_modal(!busy)
            .easy_close(false)
            .use_default_close(!busy)
            .show_close_in_title(!busy)
            .on_close(|this, _, cx| this.close(cx))
            .child(body);
        for button in self.footer(cx) {
            dialog = dialog.button(button);
        }
        dialog.build(self, window, cx)
    }
}
