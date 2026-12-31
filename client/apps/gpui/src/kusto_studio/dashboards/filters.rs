//! The filter bar: one control for each dashboard filter on the page.

use gpui::prelude::*;
use gpui::{AnyElement, Context, Window, div, px};
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::Input;
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};
use sqlly_kusto::dashboard::{
    Choice, Choices, ParamKind, ParamValue, Parameter, Selection, TimeRange, TimeUnit,
    parse_datetime,
};

use super::board::{Board, Lists};
use super::view::{dim, failure_text, hold_text, warn};
use crate::chosen_button::ChosenButton as _;
use crate::localization;
use crate::theme::Theme;

const RANGES: [(u32, TimeUnit); 8] = [
    (15, TimeUnit::Minutes),
    (1, TimeUnit::Hours),
    (4, TimeUnit::Hours),
    (24, TimeUnit::Hours),
    (3, TimeUnit::Days),
    (7, TimeUnit::Days),
    (30, TimeUnit::Days),
    (3, TimeUnit::Months),
];
/// Values listed at once; searching reaches the rest.
const LISTED: usize = 200;

pub(super) fn range_name(range: TimeRange) -> String {
    match range {
        TimeRange::Last { count: 1, unit } => localization::text(match unit {
            TimeUnit::Minutes => "kusto_studio.dashboards.filter.last_minute",
            TimeUnit::Hours => "kusto_studio.dashboards.filter.last_hour",
            TimeUnit::Days => "kusto_studio.dashboards.filter.last_day",
            TimeUnit::Weeks => "kusto_studio.dashboards.filter.last_week",
            TimeUnit::Months => "kusto_studio.dashboards.filter.last_month",
        }),
        TimeRange::Last { count, unit } => localization::format(
            match unit {
                TimeUnit::Minutes => "kusto_studio.dashboards.filter.last_minutes",
                TimeUnit::Hours => "kusto_studio.dashboards.filter.last_hours",
                TimeUnit::Days => "kusto_studio.dashboards.filter.last_days",
                TimeUnit::Weeks => "kusto_studio.dashboards.filter.last_weeks",
                TimeUnit::Months => "kusto_studio.dashboards.filter.last_months",
            },
            &[("count", localization::count(count))],
        ),
        TimeRange::Fixed { start_ms, end_ms } => {
            let at = |ms| {
                chrono::DateTime::from_timestamp_millis(ms)
                    .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
                    .unwrap_or_default()
            };
            localization::format(
                "kusto_studio.dashboards.filter.fixed_range",
                &[("from", at(start_ms)), ("to", at(end_ms))],
            )
        }
    }
}

impl Board {
    pub(super) fn filter_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let shown: Vec<Parameter> = self
            .doc
            .parameters
            .iter()
            .filter(|p| p.shown_on(&self.page))
            .cloned()
            .collect();
        if shown.is_empty() {
            return div().into_any_element();
        }
        let s = Theme::scaled;
        let mut bar = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_start()
            .gap(px(s(10.0)));
        for parameter in &shown {
            let control = self.control(parameter, window, cx);
            let waits = self.list_waits(&parameter.id, cx);
            bar = bar.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(s(2.0)))
                    .child(dim(parameter.label.clone()))
                    .child(control)
                    .children(waits)
                    .children(
                        Some(parameter.description.trim())
                            .filter(|d| !d.is_empty())
                            .map(|d| dim(d.to_string())),
                    ),
            );
        }
        if !self.values.is_empty() {
            bar = bar.child(crate::kusto_studio::kit::beside_boxes(
                Button::new("kusto-dashboard-reset")
                    .small()
                    .outline()
                    .label(localization::text(
                        "kusto_studio.dashboards.filter.reset_button",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| this.reset_filters(cx))),
            ));
        }
        let open = self
            .open_filter
            .clone()
            .and_then(|id| shown.iter().find(|p| p.id == id).cloned());
        let panel = open.map(|parameter| match &parameter.kind {
            ParamKind::TimeRange { .. } => self.range_panel(&parameter, window, cx),
            _ => self.values_panel(&parameter, window, cx),
        });
        div()
            .flex()
            .flex_col()
            .gap(px(s(6.0)))
            .child(bar)
            .children(panel)
            .into_any_element()
    }

    fn toggle_filter(&mut self, id: &str, cx: &mut Context<Self>) {
        self.open_filter = (self.open_filter.as_deref() != Some(id)).then(|| id.to_string());
        self.search.clear();
        self.custom_range = Default::default();
        for field in ["filter/search", "filter/from", "filter/to"] {
            self.fields.remove(field);
        }
        cx.notify();
    }

    fn control(
        &mut self,
        parameter: &Parameter,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = parameter.id.clone();
        let element = gpui::ElementId::Name(format!("filter-{id}").into());
        let value = self.value(&id).unwrap_or_else(|| parameter.default_value());
        match (&parameter.kind, value) {
            (ParamKind::TimeRange { .. }, ParamValue::Range(range)) => {
                let board = cx.entity().downgrade();
                Button::new(element)
                    .small()
                    .outline()
                    .dropdown_caret(true)
                    .label(range_name(range))
                    .dropdown_menu(move |mut menu, _, _| {
                        for (count, unit) in RANGES {
                            let choice = TimeRange::Last { count, unit };
                            let (board, id) = (board.clone(), id.clone());
                            menu = menu.item(
                                PopupMenuItem::new(range_name(choice))
                                    .checked(choice == range)
                                    .on_click(move |_, _, app| {
                                        let _ = board.update(app, |this, cx| {
                                            this.set_value(&id, ParamValue::Range(choice), cx);
                                        });
                                    }),
                            );
                        }
                        let (board, id) = (board.clone(), id.clone());
                        menu.item(
                            PopupMenuItem::new(localization::text(
                                "kusto_studio.dashboards.filter.custom_range_item",
                            ))
                            .on_click(move |_, _, app| {
                                let _ = board.update(app, |this, cx| {
                                    if this.open_filter.as_deref() != Some(id.as_str()) {
                                        this.toggle_filter(&id, cx);
                                    }
                                });
                            }),
                        )
                    })
                    .into_any_element()
            }
            (ParamKind::FreeText { .. }, ParamValue::Text(text)) => {
                let state = self.line(
                    &format!("filter/{id}"),
                    &text,
                    window,
                    cx,
                    move |this, text, done, cx| {
                        if done {
                            this.set_value(&id, ParamValue::Text(text), cx);
                        }
                    },
                );
                div()
                    .w(px(Theme::scaled(180.0)))
                    .child(Input::new(&state).small())
                    .into_any_element()
            }
            (ParamKind::Select { .. }, ParamValue::Selection(selection)) => {
                let label = self.selection_name(parameter, &selection);
                Button::new(element)
                    .small()
                    .dropdown_caret(true)
                    .chosen(self.open_filter.as_deref() == Some(id.as_str()))
                    .label(label)
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_filter(&id, cx)))
                    .into_any_element()
            }
            (ParamKind::DataSource { .. }, ParamValue::Source(chosen)) => {
                let board = cx.entity().downgrade();
                let sources: Vec<(String, String)> = self
                    .doc
                    .sources
                    .iter()
                    .map(|s| (s.id.clone(), s.name.clone()))
                    .collect();
                let name = sources
                    .iter()
                    .find(|(id, _)| *id == chosen)
                    .map(|(_, name)| name.clone())
                    .unwrap_or_else(|| {
                        localization::text("kusto_studio.dashboards.filter.choose_source")
                    });
                Button::new(element)
                    .small()
                    .outline()
                    .dropdown_caret(true)
                    .label(name)
                    .dropdown_menu(move |mut menu, _, _| {
                        for (source, name) in &sources {
                            let (board, id) = (board.clone(), id.clone());
                            let source = source.clone();
                            menu = menu.item(
                                PopupMenuItem::new(name.clone())
                                    .checked(source == chosen)
                                    .on_click(move |_, _, app| {
                                        let value = ParamValue::Source(source.clone());
                                        let _ = board.update(app, |this, cx| {
                                            this.set_value(&id, value, cx);
                                        });
                                    }),
                            );
                        }
                        menu
                    })
                    .into_any_element()
            }
            // The kind changed under a value set earlier.
            _ => div().into_any_element(),
        }
    }

    fn choices(&self, parameter: &Parameter) -> Vec<Choice> {
        match &parameter.kind {
            ParamKind::Select {
                choices: Choices::Fixed { values },
                ..
            } => values.clone(),
            _ => self
                .options
                .get(&parameter.id)
                .map(|o| o.values.clone())
                .unwrap_or_default(),
        }
    }

    fn selection_name(&self, parameter: &Parameter, selection: &Selection) -> String {
        let choices = self.choices(parameter);
        let label = |value: &str| {
            choices
                .iter()
                .find(|c| c.value == value)
                .map_or_else(|| value.to_string(), |c| c.label().to_string())
        };
        match selection {
            Selection::None => localization::text("kusto_studio.dashboards.filter.none"),
            Selection::All => localization::text("kusto_studio.dashboards.filter.all"),
            Selection::First => match choices.first() {
                Some(first) => first.label().to_string(),
                None => localization::text("kusto_studio.dashboards.filter.first"),
            },
            Selection::Values(values) => match values.as_slice() {
                [] => localization::text("kusto_studio.dashboards.filter.none"),
                [one] => label(one),
                many => localization::format(
                    "kusto_studio.dashboards.filter.many",
                    &[("count", localization::count(many.len()))],
                ),
            },
        }
    }

    fn panel() -> gpui::Div {
        let s = Theme::scaled;
        div()
            .max_w(px(s(520.0)))
            .p(px(s(10.0)))
            .rounded(px(s(6.0)))
            .border_1()
            .border_color(Theme::border())
            .bg(Theme::panel_bg())
            .flex()
            .flex_col()
            .gap(px(s(8.0)))
    }

    fn range_panel(
        &mut self,
        parameter: &Parameter,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let from = self.line("filter/from", "", window, cx, |this, text, _, cx| {
            this.custom_range.0 = text;
            cx.notify();
        });
        let to = self.line("filter/to", "", window, cx, |this, text, _, cx| {
            this.custom_range.1 = text;
            cx.notify();
        });
        let range = match (
            parse_datetime(&self.custom_range.0),
            parse_datetime(&self.custom_range.1),
        ) {
            (Some(from), Some(to)) if from < to => Some(TimeRange::Fixed {
                start_ms: from.timestamp_millis(),
                end_ms: to.timestamp_millis(),
            }),
            _ => None,
        };
        let id = parameter.id.clone();
        let field = |label: String, state| {
            div()
                .flex_1()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(dim(label))
                .child(Input::new(state).small())
        };
        Self::panel()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(Theme::scaled(8.0)))
                    .child(field(
                        localization::text("kusto_studio.dashboards.filter.from_label"),
                        &from,
                    ))
                    .child(field(
                        localization::text("kusto_studio.dashboards.filter.to_label"),
                        &to,
                    )),
            )
            .child(dim(localization::text(
                "kusto_studio.dashboards.filter.range_hint",
            )))
            .child(
                div().flex().flex_row().child(
                    Button::new("kusto-dashboard-range")
                        .small()
                        .primary()
                        .label(localization::text(
                            "kusto_studio.dashboards.filter.apply_button",
                        ))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(range) = range {
                                this.notice = None;
                                this.set_value(&id, ParamValue::Range(range), cx);
                                this.toggle_filter(&id, cx);
                            } else {
                                this.notice = Some(localization::text(
                                    "kusto_studio.dashboards.filter.range_invalid",
                                ));
                                cx.notify();
                            }
                        })),
                ),
            )
            .into_any_element()
    }

    /// Why a filter has no values yet, and the button that loads them.
    fn list_waits(&self, id: &str, cx: &mut Context<Self>) -> Option<AnyElement> {
        let hold = self.lists.get(id)?.waits.as_ref()?;
        let s = Theme::scaled;
        let text = hold_text(
            hold,
            "kusto_studio.dashboards.filter.paid_model_waiting",
            "kusto_studio.dashboards.filter.outside_waiting",
        );
        let load = id.to_string();
        Some(
            div()
                .flex()
                .flex_col()
                .items_start()
                .gap(px(s(4.0)))
                .max_w(px(s(360.0)))
                .child(warn(text))
                .child(
                    Button::new(gpui::ElementId::Name(format!("load-{id}").into()))
                        .xsmall()
                        .outline()
                        .label(super::edit::load_values_label())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.load_lists(Lists::One(&load), cx);
                            cx.notify();
                        })),
                )
                .into_any_element(),
        )
    }

    fn values_panel(
        &mut self,
        parameter: &Parameter,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let ParamKind::Select {
            multi, include_all, ..
        } = &parameter.kind
        else {
            return div().into_any_element();
        };
        let (multi, include_all) = (*multi, *include_all);
        let search = self.line("filter/search", "", window, cx, |this, text, _, cx| {
            this.search = text;
            cx.notify();
        });
        let s = Theme::scaled;
        let mut panel = Self::panel().child(Input::new(&search).small());
        if let Some(list) = self.lists.get(&parameter.id) {
            if list.running.is_some() {
                panel = panel.child(crate::kusto_studio::kit::loading());
            }
            if let Some(failure) = &list.failed {
                panel = panel.child(dim(failure_text(failure)));
                if let super::board::Failure::Fetch(error) = failure {
                    panel = panel.child(crate::kusto_studio::kit::error_block(error));
                }
            }
            if list.masked {
                panel = panel.child(dim(localization::text(
                    "kusto_studio.dashboards.filter.values_masked",
                )));
            }
            if let Some(column) = &list.no_column {
                panel = panel.child(dim(localization::format(
                    "kusto_studio.dashboards.filter.no_column",
                    &[("name", column)],
                )));
            }
        }
        if self.options.get(&parameter.id).is_some_and(|o| !o.complete) {
            panel = panel.child(dim(localization::text(
                "kusto_studio.dashboards.filter.list_cut",
            )));
        }
        let selection = match self.value(&parameter.id) {
            Some(ParamValue::Selection(selection)) => selection,
            _ => Selection::None,
        };
        let choices = self.choices(parameter);
        let picked: Vec<String> = match &selection {
            Selection::Values(values) => values.clone(),
            Selection::First => choices
                .first()
                .map(|c| c.value.clone())
                .into_iter()
                .collect(),
            Selection::None | Selection::All => Vec::new(),
        };
        let mut list = div()
            .id("kusto-dashboard-values")
            .max_h(px(s(240.0)))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(s(4.0)));
        if include_all {
            let id = parameter.id.clone();
            list = list.child(
                Checkbox::new("kusto-dashboard-all")
                    .checked(selection == Selection::All)
                    .label(localization::text("kusto_studio.dashboards.filter.all"))
                    .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                        let next = if *checked {
                            Selection::All
                        } else {
                            Selection::None
                        };
                        this.set_value(&id, ParamValue::Selection(next), cx);
                    })),
            );
        }
        let wanted = self.search.trim().to_lowercase();
        let matches: Vec<&Choice> = choices
            .iter()
            .filter(|c| wanted.is_empty() || c.label().to_lowercase().contains(&wanted))
            .collect();
        for (i, choice) in matches.iter().take(LISTED).enumerate() {
            let id = parameter.id.clone();
            let value = choice.value.clone();
            let picked_now = picked.clone();
            list = list.child(
                Checkbox::new(("kusto-dashboard-value", i))
                    .checked(picked.contains(&value))
                    .label(choice.label().to_string())
                    .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                        let mut next = picked_now.clone();
                        if multi {
                            next.retain(|v| *v != value);
                            if *checked {
                                next.push(value.clone());
                            }
                        } else {
                            next = vec![value.clone()];
                        }
                        let chosen = if next.is_empty() {
                            Selection::None
                        } else {
                            Selection::Values(next)
                        };
                        this.set_value(&id, ParamValue::Selection(chosen), cx);
                        if !multi {
                            this.toggle_filter(&id, cx);
                        }
                    })),
            );
        }
        if matches.len() > LISTED {
            list = list.child(dim(localization::format(
                "kusto_studio.dashboards.filter.more_values",
                &[
                    ("shown", localization::count(LISTED)),
                    ("total", localization::count(matches.len())),
                ],
            )));
        }
        let id = parameter.id.clone();
        panel
            .child(list)
            .child(
                div().flex().flex_row().child(
                    Button::new("kusto-dashboard-values-close")
                        .small()
                        .outline()
                        .label(localization::text(
                            "kusto_studio.dashboards.filter.close_button",
                        ))
                        .on_click(cx.listener(move |this, _, _, cx| this.toggle_filter(&id, cx))),
                ),
            )
            .into_any_element()
    }
}
