//! The staged file: totals, target, columns, rows, templates and the load.

use gpui::prelude::*;
use gpui::{AnyElement, Context, Div, Hsla, Render, Window, div, px};
use gpui_component::Disableable as _;
use gpui_component::IndexPath;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputState};
use gpui_component::select::{Select, SelectEvent, SelectState};
use sqlly_services::staged_import::stage::{RowRange, RowState};
use sqlly_services::staged_import::target;
use sqlly_services::staged_import::{
    DateOrder, FileKind, NumberStyle, QuestionKind, Reason, Totals, ValueType, encoding,
};

use super::start::{dim, field, grid_box, heading, line, section};
use super::{
    Busy, ColumnEditor, DELIMITERS, EDITOR_FIELDS, FILTERS, HEADERS, PAGE_ROWS, RowEditor,
    Snapshot, StagedImport, blank_as_none, distinct, kit, position, reasons_text, type_labels,
    write_refusal,
};
use crate::import_profile::ImportProfile;
use crate::localization::{self, count, format, text};
use crate::theme::Theme;

impl Render for StagedImport {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.controls_stale) {
            self.sync_controls(window, cx);
        }
        self.build_column_editor(window, cx);
        self.build_row_editor(window, cx);

        let mut page = kit::page(
            "staged-import",
            text("workbench.staged_import.tab_title"),
            text("workbench.staged_import.ui.summary"),
        );
        if let Some(name) = self.file_name() {
            page = page.child(heading(name));
        }
        if let Some(busy) = self.busy {
            page = page.child(self.busy_line(busy, cx));
        }
        if let Some(error) = &self.error {
            page = page.child(
                div()
                    .text_color(Theme::error())
                    .child(localization::message(&error.0)),
            );
        }
        page = page.children(
            self.notices
                .iter()
                .cloned()
                .map(|notice| div().child(notice)),
        );
        if self.snapshot.is_some() {
            page.child(self.staged_page(cx))
        } else if self.file.is_some() {
            page.child(self.format_page(cx))
        } else {
            page.child(self.drop_zone(cx)).child(self.kept_list(cx))
        }
    }
}

fn colored(color: Hsla, text: String) -> Div {
    div().text_color(color).child(text)
}

fn range_text(ranges: &[RowRange]) -> String {
    ranges
        .iter()
        .map(|range| {
            if range.first_line == range.last_line {
                range.first_line.to_string()
            } else {
                format!("{}-{}", range.first_line, range.last_line)
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

impl StagedImport {
    fn file_name(&self) -> Option<String> {
        if let Some(snapshot) = &self.snapshot {
            return Some(snapshot.file.clone());
        }
        let name = self.file.as_ref()?.file_name()?;
        Some(name.to_string_lossy().into_owned())
    }

    /// Put what the state holds into the input fields.
    fn sync_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let set = |input: &gpui::Entity<InputState>,
                   value: String,
                   window: &mut Window,
                   cx: &mut Context<Self>| {
            input.update(cx, |input, cx| input.set_value(value, window, cx));
        };
        let pick = |select: &gpui::Entity<SelectState<Vec<String>>>,
                    at: Option<usize>,
                    window: &mut Window,
                    cx: &mut Context<Self>| {
            select.update(cx, |select, cx| {
                select.set_selected_index(at.map(IndexPath::new), window, cx);
            });
        };
        let fill = |select: &gpui::Entity<SelectState<Vec<String>>>,
                    items: Vec<String>,
                    window: &mut Window,
                    cx: &mut Context<Self>| {
            select.update(cx, |select, cx| select.set_items(items, window, cx));
        };
        let controls = &self.controls;
        pick(
            &controls.delimiter,
            DELIMITERS
                .iter()
                .position(|known| *known == self.overrides.delimiter),
            window,
            cx,
        );
        let encoding_at = match &self.overrides.encoding {
            None => Some(0),
            Some(name) => encoding::CHOICES
                .iter()
                .position(|known| known.eq_ignore_ascii_case(name))
                .map(|at| at + 1),
        };
        pick(&controls.encoding, encoding_at, window, cx);
        pick(
            &controls.header,
            HEADERS
                .iter()
                .position(|known| *known == self.overrides.has_header),
            window,
            cx,
        );
        pick(
            &controls.filter,
            FILTERS.iter().position(|known| *known == self.filter),
            window,
            cx,
        );
        if let Some(found) = &self.inspection {
            let at = found
                .format
                .sheet
                .as_ref()
                .and_then(|sheet| found.sheets.iter().position(|known| known == sheet));
            fill(&controls.sheet, found.sheets.clone(), window, cx);
            pick(&controls.sheet, at, window, cx);
            set(
                &controls.skip,
                found.format.skip_rows.to_string(),
                window,
                cx,
            );
        }
        fill(
            &controls.template,
            distinct(self.templates.iter().map(ImportProfile::label)),
            window,
            cx,
        );
        let connection = self
            .profile
            .as_ref()
            .and_then(|profile| self.connections.iter().position(|c| c.id == profile.id));
        pick(&controls.connection, connection, window, cx);
        let profile = self.profile.as_ref();
        set(
            &controls.database,
            profile.and_then(|p| p.database.clone()).unwrap_or_default(),
            window,
            cx,
        );
        let Some(snapshot) = &self.snapshot else {
            set(&controls.table, String::new(), window, cx);
            return;
        };
        let target = &snapshot.settings.target;
        if target.table.is_empty() {
            let schema = profile.map(target::default_schema).unwrap_or_default();
            set(&controls.schema, schema, window, cx);
        } else {
            set(&controls.schema, target.schema.clone(), window, cx);
            set(&controls.table, target.table.clone(), window, cx);
        }
        set(
            &controls.nulls,
            snapshot.settings.rules.null_tokens.join(", "),
            window,
            cx,
        );
        fill(
            &controls.replace_column,
            distinct(snapshot.columns.iter().cloned()),
            window,
            cx,
        );
    }

    fn build_column_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(column), None, Some(snapshot)) =
            (self.selected_column, &self.column_editor, &self.snapshot)
        else {
            return;
        };
        let Some(plan) = snapshot.settings.columns.get(column) else {
            return;
        };
        let name = plan.target.clone().unwrap_or_default();
        let ty_at = ValueType::ALL.iter().position(|ty| *ty == plan.ty);
        let targets = self.target_labels();
        let target_at = match &plan.target {
            None => Some(0),
            Some(target) => targets.iter().position(|known| known == target),
        };
        let name = cx.new(|cx| {
            let mut state = InputState::new(window, cx);
            state.set_value(name, window, cx);
            state
        });
        let ty =
            cx.new(|cx| SelectState::new(type_labels(), ty_at.map(IndexPath::new), window, cx));
        let target =
            cx.new(|cx| SelectState::new(targets, target_at.map(IndexPath::new), window, cx));
        let subscriptions = vec![
            cx.subscribe_in(
                &ty,
                window,
                move |this, _, SelectEvent::Confirm(value): &SelectEvent<Vec<String>>, _, cx| {
                    let Some(at) = position(&type_labels(), value.as_ref()) else {
                        return;
                    };
                    this.change(cx, move |settings, snapshot| {
                        let target = settings.columns[column].target.clone();
                        snapshot.profiles[column]
                            .retype(&mut settings.columns[column], ValueType::ALL[at]);
                        settings.columns[column].target = target;
                    });
                },
            ),
            cx.subscribe_in(
                &target,
                window,
                move |this, _, SelectEvent::Confirm(value): &SelectEvent<Vec<String>>, _, cx| {
                    let picked = position(&this.target_labels(), value.as_ref());
                    let found = picked
                        .and_then(|at| at.checked_sub(1))
                        .and_then(|at| this.shape.as_ref()?.columns.get(at).cloned());
                    let Some(db) = this.profile.as_ref().map(|p| p.database_type) else {
                        return;
                    };
                    this.change(cx, move |settings, snapshot| {
                        let plan = &mut settings.columns[column];
                        match &found {
                            Some(found) => {
                                target::fit_to(plan, found, &snapshot.profiles[column], db);
                            }
                            None => plan.target = None,
                        }
                    });
                },
            ),
        ];
        self.column_editor = Some(ColumnEditor {
            column,
            name,
            ty,
            target,
            _subscriptions: subscriptions,
        });
    }

    /// The columns of an existing table, after the choice to leave one out.
    fn target_labels(&self) -> Vec<String> {
        let mut labels = vec![text("workbench.staged_import.ui.left_out")];
        if let Some(shape) = &self.shape {
            labels.extend(shape.columns.iter().map(|column| column.name.clone()));
        }
        labels
    }

    fn build_row_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(at), None, Some(snapshot)) =
            (self.selected_row, &self.row_editor, &self.snapshot)
        else {
            return;
        };
        let Some(row) = snapshot.rows.get(at).cloned() else {
            return;
        };
        // The cells with a reason first, then the others while there is room.
        let mut order: Vec<usize> = Vec::new();
        let named = row.reasons.iter().filter_map(|(column, _)| *column);
        for column in named.chain(0..snapshot.columns.len()) {
            if column < snapshot.columns.len() && !order.contains(&column) {
                order.push(column);
            }
        }
        order.truncate(EDITOR_FIELDS);
        let fields = order
            .into_iter()
            .map(|column| {
                let value = row
                    .cells
                    .get(column)
                    .and_then(|cell| cell.shown())
                    .unwrap_or_default()
                    .to_string();
                let input = cx.new(|cx| {
                    let mut state = InputState::new(window, cx);
                    state.set_value(value, window, cx);
                    state
                });
                (column, input)
            })
            .collect();
        self.row_editor = Some(RowEditor { row, fields });
    }

    fn busy_line(&self, busy: Busy, cx: &mut Context<Self>) -> Div {
        let what = match busy {
            Busy::Inspecting => text("workbench.staged_import.ui.busy_inspecting"),
            Busy::Reading(rows) => format(
                "workbench.staged_import.ui.busy_reading",
                &[("count", count(rows))],
            ),
            Busy::Checking => text("workbench.staged_import.ui.busy_checking"),
            Busy::Describing => text("workbench.staged_import.ui.busy_describing"),
            Busy::Loading(None) => text("workbench.staged_import.ui.busy_starting"),
            Busy::Loading(Some(totals)) => format(
                "workbench.staged_import.ui.busy_loading",
                &[
                    ("loaded", count(totals.loaded)),
                    ("waiting", count(totals.waiting + totals.unsure)),
                ],
            ),
        };
        let can_stop = !matches!(busy, Busy::Inspecting | Busy::Describing);
        line()
            .items_center()
            .child(dim(what))
            .when(can_stop, |row| {
                row.child(
                    Button::new("staged-import-stop")
                        .label(text("workbench.staged_import.ui.stop"))
                        .on_click(cx.listener(|this, _, _, _| {
                            if let Some(stop) = &this.stop {
                                stop.0.cancel();
                            }
                        })),
                )
            })
    }

    fn staged_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(snapshot) = &self.snapshot else {
            return div().into_any_element();
        };
        section()
            .gap(px(Theme::scaled(18.0)))
            .child(self.totals_section(&snapshot.totals))
            .children(
                snapshot
                    .left_lists
                    .as_ref()
                    .map(|why| colored(Theme::warning(), localization::message(why))),
            )
            .child(self.target_section(snapshot, cx))
            .child(self.columns_section(snapshot, cx))
            .child(self.rows_section(snapshot, cx))
            .child(self.template_section(cx))
            .child(self.load_section(snapshot, cx))
            .child(line().child(self.back_button(cx)))
            .into_any_element()
    }

    fn totals_section(&self, totals: &Totals) -> Div {
        let card = |label: String, value: u64, tint: Option<Hsla>| {
            kit::card(label, count(value), None, tint.filter(|_| value > 0))
        };
        section()
            .child(
                kit::card_row()
                    .child(card(
                        text("workbench.staged_import.ui.read"),
                        totals.read,
                        None,
                    ))
                    .child(card(
                        text("workbench.staged_import.state.loaded"),
                        totals.loaded,
                        Some(Theme::success()),
                    ))
                    .child(card(
                        text("workbench.staged_import.state.quarantined"),
                        totals.quarantined,
                        Some(Theme::warning()),
                    ))
                    .child(card(
                        text("workbench.staged_import.state.skipped"),
                        totals.skipped,
                        None,
                    ))
                    .child(card(
                        text("workbench.staged_import.state.waiting"),
                        totals.waiting,
                        None,
                    ))
                    .when(totals.unsure > 0, |row| {
                        row.child(card(
                            text("workbench.staged_import.state.unsure"),
                            totals.unsure,
                            Some(Theme::error()),
                        ))
                    }),
            )
            .when(!totals.adds_up(), |section| {
                section.child(colored(
                    Theme::error(),
                    text("workbench.staged_import.ui.does_not_add_up"),
                ))
            })
    }

    fn target_section(&self, snapshot: &Snapshot, cx: &mut Context<Self>) -> Div {
        let busy = self.busy.is_some();
        let controls = &self.controls;
        let settings = &snapshot.settings;
        let mut out = section()
            .child(heading(text("workbench.staged_import.ui.target_title")))
            .child(
                line()
                    .child(field(
                        text("workbench.staged_import.ui.connection"),
                        Select::new(&controls.connection).disabled(busy).w_full(),
                    ))
                    .child(field(
                        text("workbench.staged_import.ui.database"),
                        Input::new(&controls.database).w_full(),
                    ))
                    .child(field(
                        text("workbench.staged_import.ui.schema"),
                        Input::new(&controls.schema).w_full(),
                    ))
                    .child(field(
                        text("workbench.staged_import.ui.table"),
                        Input::new(&controls.table).w_full(),
                    ))
                    .child(
                        Button::new("staged-import-use-table")
                            .label(text("workbench.staged_import.ui.use_table"))
                            .disabled(busy || self.profile.is_none())
                            .on_click(cx.listener(|this, _, _, cx| this.use_table(cx))),
                    ),
            );
        if let Some(refusal) = self.profile.as_ref().and_then(write_refusal) {
            out = out.child(colored(Theme::warning(), refusal));
        }
        if settings.target.table.is_empty() {
            return out.child(dim(text("workbench.staged_import.ui.target_hint")));
        }
        let Some(profile) = self.profile.as_ref() else {
            return out;
        };
        let db = profile.database_type;
        out = out.children(
            target::caveats(settings, &snapshot.profiles, db)
                .iter()
                .map(|caveat| dim(localization::message(caveat))),
        );
        if settings.target.create && !snapshot.table_made {
            let ddl = target::create_sql(settings, db);
            let shown = ddl.clone();
            return out
                .child(format(
                    "workbench.staged_import.ui.will_create",
                    &[("table", settings.target.label())],
                ))
                .child(
                    div()
                        .font_family(Theme::editor_font_family())
                        .text_size(px(Theme::font_size_ratio(0.85)))
                        .children(shown.lines().map(|text| div().child(text.to_string()))),
                )
                .child(
                    line().child(
                        Button::new("staged-import-open-ddl")
                            .label(text("workbench.staged_import.ui.open_ddl"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(profile) = &this.profile {
                                    this.ctx.open_query(
                                        profile,
                                        text("workbench.staged_import.ui.ddl_title"),
                                        ddl.clone(),
                                        cx,
                                    );
                                }
                            })),
                    ),
                );
        }
        out = out.child(format(
            "workbench.staged_import.ui.will_append",
            &[("table", settings.target.label())],
        ));
        if let Some(shape) = &self.shape {
            let unfilled = target::unfilled(settings, shape);
            if !unfilled.is_empty() {
                out = out.child(colored(
                    Theme::error(),
                    format(
                        "workbench.staged_import.ui.unfilled",
                        &[("columns", unfilled.join(", "))],
                    ),
                ));
            }
        }
        out
    }

    fn columns_section(&self, snapshot: &Snapshot, cx: &mut Context<Self>) -> Div {
        let busy = self.busy.is_some();
        let rules = &snapshot.settings.rules;
        let questions = snapshot.questions.iter().enumerate().map(|(at, question)| {
            let (first, second) = match question.kind {
                QuestionKind::DateOrder => (
                    text("workbench.staged_import.ui.day_first"),
                    text("workbench.staged_import.ui.month_first"),
                ),
                QuestionKind::NumberStyle => (
                    text("workbench.staged_import.ui.decimal_point"),
                    text("workbench.staged_import.ui.decimal_comma"),
                ),
                QuestionKind::SerialDates => (
                    text("workbench.staged_import.ui.excel_dates"),
                    text("workbench.staged_import.ui.not_dates"),
                ),
            };
            let (column, kind) = (question.column, question.kind);
            let answer = |id: &'static str, label: String, yes: bool, cx: &mut Context<Self>| {
                Button::new((id, at))
                    .label(label)
                    .disabled(busy)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.answer(column, kind, yes, cx);
                    }))
            };
            line()
                .items_center()
                .child(colored(
                    Theme::warning(),
                    localization::message(&question.text),
                ))
                .child(answer("staged-import-answer-a", first, true, cx))
                .child(answer("staged-import-answer-b", second, false, cx))
        });
        let questions: Vec<Div> = questions.collect();
        section()
            .child(heading(text("workbench.staged_import.ui.columns_title")))
            .children(questions)
            .child(dim(text("workbench.staged_import.ui.columns_hint")))
            .children(
                self.column_grid
                    .clone()
                    .map(|grid| grid_box(240.0).child(grid)),
            )
            .children(self.column_panel(snapshot, cx))
            .child(
                line()
                    .child(field(
                        text("workbench.staged_import.ui.null_markers"),
                        Input::new(&self.controls.nulls).w_full(),
                    ))
                    .child(
                        Button::new("staged-import-nulls")
                            .label(text("workbench.staged_import.ui.apply"))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.apply_rules(cx))),
                    ),
            )
            .child(
                Checkbox::new("staged-import-empty-null")
                    .checked(rules.empty_is_null)
                    .disabled(busy)
                    .label(text("workbench.staged_import.ui.empty_is_null"))
                    .on_click(cx.listener(|this, on: &bool, _, cx| {
                        let on = *on;
                        this.change(cx, move |settings, _| settings.rules.empty_is_null = on);
                    })),
            )
            .when(snapshot.format.kind == FileKind::Delimited, |section| {
                section.child(
                    Checkbox::new("staged-import-fill-short")
                        .checked(rules.fill_short_rows)
                        .disabled(busy)
                        .label(text("workbench.staged_import.ui.fill_short_rows"))
                        .on_click(cx.listener(|this, on: &bool, _, cx| {
                            let on = *on;
                            this.change(cx, move |settings, _| {
                                settings.rules.fill_short_rows = on;
                            });
                        })),
                )
            })
            .when(snapshot.format.kind == FileKind::Excel, |section| {
                section.child(
                    Checkbox::new("staged-import-errors-null")
                        .checked(rules.errors_as_null)
                        .disabled(busy)
                        .label(text("workbench.staged_import.ui.errors_as_null"))
                        .on_click(cx.listener(|this, on: &bool, _, cx| {
                            let on = *on;
                            this.change(cx, move |settings, _| {
                                settings.rules.errors_as_null = on;
                            });
                        })),
                )
            })
    }

    fn answer(&mut self, column: usize, kind: QuestionKind, first: bool, cx: &mut Context<Self>) {
        self.change(cx, move |settings, _| {
            let plan = &mut settings.columns[column];
            match kind {
                QuestionKind::DateOrder => {
                    plan.date_order = Some(if first {
                        DateOrder::DayFirst
                    } else {
                        DateOrder::MonthFirst
                    });
                }
                QuestionKind::NumberStyle => {
                    plan.number = Some(if first {
                        NumberStyle::Point
                    } else {
                        NumberStyle::Comma
                    });
                }
                QuestionKind::SerialDates => plan.serial_dates = Some(first),
            }
        });
    }

    /// Controls for the selected column.
    fn column_panel(&self, snapshot: &Snapshot, cx: &mut Context<Self>) -> Option<Div> {
        let editor = self.column_editor.as_ref()?;
        let plan = snapshot.settings.columns.get(editor.column)?;
        let profile = snapshot.profiles.get(editor.column)?;
        let busy = self.busy.is_some();
        let column = editor.column;
        let into_existing =
            !snapshot.settings.target.create && !snapshot.settings.target.table.is_empty();
        let mut controls = line();
        if into_existing {
            if self.shape.is_none() {
                controls = controls.child(dim(text("workbench.staged_import.ui.look_up_first")));
            } else {
                controls = controls.child(field(
                    text("workbench.staged_import.ui.goes_to"),
                    Select::new(&editor.target).disabled(busy).w_full(),
                ));
            }
        } else {
            let name = editor.name.clone();
            controls = controls
                .child(field(
                    text("workbench.staged_import.ui.goes_to"),
                    Input::new(&editor.name).w_full(),
                ))
                .child(
                    Button::new("staged-import-rename")
                        .label(text("workbench.staged_import.ui.apply"))
                        .disabled(busy)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let target = blank_as_none(&name.read(cx).value());
                            this.change(cx, move |settings, _| {
                                settings.columns[column].target = target;
                            });
                        })),
                )
                .child(
                    Button::new("staged-import-leave-out")
                        .label(text("workbench.staged_import.ui.leave_out"))
                        .disabled(busy || plan.target.is_none())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.change(cx, move |settings, _| {
                                settings.columns[column].target = None;
                            });
                        })),
                )
                .child(field(
                    text("workbench.staged_import.ui.read_as"),
                    Select::new(&editor.ty).disabled(busy).w_full(),
                ));
        }
        Some(
            section()
                .child(heading(plan.source.clone()))
                .child(controls)
                .children(
                    profile
                        .evidence(plan)
                        .iter()
                        .map(|why| dim(localization::message(why))),
                ),
        )
    }

    fn rows_section(&self, snapshot: &Snapshot, cx: &mut Context<Self>) -> Div {
        let busy = self.busy.is_some();
        let controls = &self.controls;
        let totals = &snapshot.totals;
        let of_filter = match self.filter {
            None => totals.read,
            Some(RowState::Waiting) => totals.waiting,
            Some(RowState::Quarantined) => totals.quarantined,
            Some(RowState::Skipped) => totals.skipped,
            Some(RowState::Loaded) => totals.loaded,
            Some(RowState::Unsure) => totals.unsure,
        };
        let page = PAGE_ROWS as u64;
        let last = (self.offset + snapshot.rows.len() as u64).min(of_filter);
        let (offset, filter) = (self.offset, self.filter);
        let refused = snapshot
            .reasons
            .iter()
            .any(|(_, reason, _)| matches!(reason, Reason::Refused { .. }));
        let mut out = section()
            .child(heading(text("workbench.staged_import.ui.rows_title")))
            .children(snapshot.reasons.iter().map(|(column, reason, rows)| {
                let why = localization::message(reason.message());
                let why = match column.and_then(|at| snapshot.columns.get(at)) {
                    Some(column) => format!("{column}: {why}"),
                    None => why,
                };
                dim(format(
                    "workbench.staged_import.ui.reason_count",
                    &[("count", count(*rows)), ("reason", why)],
                ))
            }))
            .child(
                line()
                    .child(field(
                        text("workbench.staged_import.ui.show"),
                        Select::new(&controls.filter).disabled(busy).w_full(),
                    ))
                    .child(
                        Button::new("staged-import-previous")
                            .label(text("workbench.staged_import.ui.previous"))
                            .disabled(busy || offset == 0)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.show_rows(filter, offset.saturating_sub(page), cx);
                            })),
                    )
                    .child(
                        Button::new("staged-import-next")
                            .label(text("workbench.staged_import.ui.next"))
                            .disabled(busy || last >= of_filter)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.show_rows(filter, offset + page, cx);
                            })),
                    )
                    .when(of_filter > 0, |row| {
                        row.child(dim(format(
                            "workbench.staged_import.ui.showing",
                            &[
                                ("first", count(offset + 1)),
                                ("last", count(last)),
                                ("total", count(of_filter)),
                            ],
                        )))
                    }),
            );
        out = if snapshot.rows.is_empty() {
            out.child(dim(text("workbench.staged_import.ui.no_rows")))
        } else {
            out.children(
                self.row_grid
                    .clone()
                    .map(|grid| grid_box(300.0).child(grid)),
            )
        };
        out = out.children(self.row_panel(snapshot, cx));
        if totals.quarantined == 0 {
            return out;
        }
        out.child(
            line()
                .child(field(
                    text("workbench.staged_import.ui.replace_in"),
                    Select::new(&controls.replace_column)
                        .disabled(busy)
                        .w_full(),
                ))
                .child(field(
                    text("workbench.staged_import.ui.find"),
                    Input::new(&controls.find).w_full(),
                ))
                .child(field(
                    text("workbench.staged_import.ui.replace_with"),
                    Input::new(&controls.replace).w_full(),
                ))
                .child(
                    Button::new("staged-import-replace")
                        .label(text("workbench.staged_import.ui.replace"))
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, _, cx| this.replace_values(cx))),
                ),
        )
        .child(dim(text("workbench.staged_import.ui.replace_hint")))
        .child(
            line()
                .child(
                    Button::new("staged-import-export")
                        .label(text("workbench.staged_import.ui.export"))
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, _, cx| this.export_quarantine(cx))),
                )
                .child(
                    Button::new("staged-import-skip-all")
                        .label(text("workbench.staged_import.ui.skip_all"))
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, _, cx| this.skip_quarantined(cx))),
                )
                .when(refused, |row| {
                    row.child(
                        Button::new("staged-import-retry")
                            .label(text("workbench.staged_import.ui.retry_refused"))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.check_again(cx))),
                    )
                }),
        )
    }

    /// The fields of the selected row.
    fn row_panel(&self, snapshot: &Snapshot, cx: &mut Context<Self>) -> Option<Div> {
        let editor = self.row_editor.as_ref()?;
        let row = &editor.row;
        let busy = self.busy.is_some();
        let open = !matches!(row.state, RowState::Loaded | RowState::Unsure);
        let extra: Vec<&str> = row
            .cells
            .iter()
            .skip(snapshot.columns.len())
            .filter_map(|cell| cell.shown())
            .collect();
        let hidden = snapshot.columns.len().saturating_sub(editor.fields.len());
        let mut out = section()
            .child(heading(format(
                "workbench.staged_import.ui.row_title",
                &[("line", row.line.to_string())],
            )))
            .when(!row.reasons.is_empty(), |section| {
                section.child(colored(
                    Theme::warning(),
                    reasons_text(row, &snapshot.columns),
                ))
            });
        if !extra.is_empty() {
            out = out.child(dim(format(
                "workbench.staged_import.ui.extra_values",
                &[("values", extra.join(", "))],
            )));
        }
        if !open {
            return Some(out.child(dim(text("workbench.staged_import.ui.row_sent"))));
        }
        out = out.child(line().children(editor.fields.iter().map(|(column, input)| {
            let name = snapshot.columns.get(*column).cloned().unwrap_or_default();
            field(name, Input::new(input).w_full())
        })));
        if hidden > 0 {
            out = out.child(dim(format(
                "workbench.staged_import.ui.hidden_fields",
                &[("count", count(hidden))],
            )));
        }
        let skipped = row.state == RowState::Skipped;
        Some(
            out.child(
                line()
                    .when(!skipped, |line| {
                        line.child(
                            Button::new("staged-import-save-row")
                                .primary()
                                .label(text("workbench.staged_import.ui.save_row"))
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, _, cx| this.save_row(cx))),
                        )
                    })
                    .child(
                        Button::new("staged-import-skip-row")
                            .label(if skipped {
                                text("workbench.staged_import.ui.take_back")
                            } else {
                                text("workbench.staged_import.ui.skip_row")
                            })
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.skip_row(cx))),
                    ),
            ),
        )
    }

    fn template_section(&self, cx: &mut Context<Self>) -> Div {
        let busy = self.busy.is_some();
        section()
            .child(heading(text("workbench.staged_import.ui.template_title")))
            .child(dim(text("workbench.staged_import.ui.template_hint")))
            .child(
                line()
                    .when(!self.templates.is_empty(), |line| {
                        line.child(field(
                            text("workbench.staged_import.ui.use_template"),
                            Select::new(&self.controls.template).disabled(busy).w_full(),
                        ))
                    })
                    .child(field(
                        text("workbench.staged_import.ui.template_name"),
                        Input::new(&self.controls.template_name).w_full(),
                    ))
                    .child(
                        Button::new("staged-import-save-template")
                            .label(text("workbench.staged_import.ui.save_template"))
                            .disabled(busy || self.profile.is_none())
                            .on_click(cx.listener(|this, _, _, cx| this.save_template(cx))),
                    ),
            )
    }

    fn load_section(&self, snapshot: &Snapshot, cx: &mut Context<Self>) -> Div {
        let busy = self.busy.is_some();
        let totals = &snapshot.totals;
        let settings = &snapshot.settings;
        let unfilled = !settings.target.create
            && self
                .shape
                .as_ref()
                .is_some_and(|shape| !target::unfilled(settings, shape).is_empty());
        let refused = self
            .profile
            .as_ref()
            .is_none_or(|profile| write_refusal(profile).is_some());
        // The connection the mapping was made for, not one picked since.
        let same_connection = self
            .profile
            .as_ref()
            .is_some_and(|profile| profile.id.0.to_string() == snapshot.connection.id);
        let something = totals.waiting > 0 || (totals.unsure > 0 && snapshot.has_receipts);
        let ready = !busy
            && something
            && snapshot.blocked.is_none()
            && !unfilled
            && !refused
            && same_connection
            && self.shape.is_some();
        let mut out = section().child(heading(text("workbench.staged_import.ui.load_title")));
        if let Some(blocked) = &snapshot.blocked {
            out = out.child(colored(Theme::warning(), localization::message(blocked)));
            if !snapshot.checked {
                out = out.child(
                    line().child(
                        Button::new("staged-import-check-again")
                            .label(text("workbench.staged_import.ui.check_again"))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.check_again(cx))),
                    ),
                );
            }
        } else if !same_connection || self.shape.is_none() {
            out = out.child(colored(
                Theme::warning(),
                text("workbench.staged_import.ui.use_table_first"),
            ));
        }
        out = self.whereabouts(out, snapshot, cx);
        out = out
            .child(
                Checkbox::new("staged-import-receipts")
                    .checked(self.receipts)
                    .disabled(busy)
                    .label(text("workbench.staged_import.ui.receipts"))
                    .on_click(cx.listener(|this, on: &bool, _, cx| {
                        this.receipts = *on;
                        cx.notify();
                    })),
            )
            .child(
                line()
                    .child(field(
                        text("workbench.staged_import.ui.chunk_rows"),
                        Input::new(&self.controls.chunk).w_full(),
                    ))
                    .when(!self.confirming, |line| {
                        line.child(
                            Button::new("staged-import-load")
                                .primary()
                                .label(format(
                                    "workbench.staged_import.ui.load",
                                    &[("count", count(totals.waiting))],
                                ))
                                .disabled(!ready)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.confirming = true;
                                    cx.notify();
                                })),
                        )
                    }),
            );
        if self.confirming && ready {
            out = out.child(self.confirm_line(snapshot, cx));
        }
        out
    }

    fn confirm_line(&self, snapshot: &Snapshot, cx: &mut Context<Self>) -> Div {
        let target = &snapshot.settings.target;
        let connection = match &snapshot.connection.database {
            Some(database) => format!("{} / {database}", snapshot.connection.name),
            None => snapshot.connection.name.clone(),
        };
        let arguments = [
            ("count", count(snapshot.totals.waiting)),
            ("table", target.label()),
            ("connection", connection),
        ];
        let question = if target.create && !snapshot.table_made {
            format("workbench.staged_import.ui.confirm_create", &arguments)
        } else {
            format("workbench.staged_import.ui.confirm_append", &arguments)
        };
        section().child(question).child(
            line()
                .child(
                    Button::new("staged-import-load-yes")
                        .primary()
                        .label(text("workbench.staged_import.ui.confirm_yes"))
                        .on_click(cx.listener(|this, _, _, cx| this.start_load(cx))),
                )
                .child(
                    Button::new("staged-import-load-no")
                        .label(text("workbench.staged_import.ui.confirm_no"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.confirming = false;
                            cx.notify();
                        })),
                ),
        )
    }

    /// Which rows of the file are in the table, and which may be.
    fn whereabouts(&self, mut out: Div, snapshot: &Snapshot, cx: &mut Context<Self>) -> Div {
        if let Some(stopped) = self.report.as_ref().and_then(|r| r.stopped.as_ref()) {
            out = out.child(colored(Theme::error(), localization::message(stopped)));
        }
        let places = &snapshot.places;
        if !places.loaded.is_empty() {
            out = out.child(format(
                "workbench.staged_import.ui.in_table",
                &[("lines", range_text(&places.loaded))],
            ));
            let more = places
                .loaded_runs
                .saturating_sub(places.loaded.len() as u64);
            if more > 0 {
                out = out.child(dim(format(
                    "workbench.staged_import.ui.more_ranges",
                    &[("count", count(more))],
                )));
            }
        }
        if places.unsure.is_empty() {
            return out;
        }
        out = out.child(colored(
            Theme::error(),
            format(
                "workbench.staged_import.ui.not_certain",
                &[("lines", range_text(&places.unsure))],
            ),
        ));
        if snapshot.has_receipts {
            return out.child(dim(text("workbench.staged_import.ui.receipts_will_tell")));
        }
        let busy = self.busy.is_some();
        out.child(dim(text("workbench.staged_import.ui.look_yourself")))
            .child(
                line()
                    .child(
                        Button::new("staged-import-are-in")
                            .label(text("workbench.staged_import.ui.they_are_in"))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.settle(true, cx))),
                    )
                    .child(
                        Button::new("staged-import-are-not-in")
                            .label(text("workbench.staged_import.ui.they_are_not"))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.settle(false, cx))),
                    ),
            )
    }
}
