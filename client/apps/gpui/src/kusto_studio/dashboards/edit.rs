//! The editor beside a dashboard: the tile, filter, data source or base
//! query chosen, or the dashboard itself. Every change is saved as it is
//! made; a changed query runs when the user asks for it.

use std::rc::Rc;

use gpui::prelude::*;
use gpui::{AnyElement, Context, Div, Window, div, px};
use gpui_component::Sizable as _;
use gpui_component::button::Button;
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, Textarea};
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};
use sqlly_kusto::dashboard::{
    Alert, AlertWatch, ApplyTo, BaseQuery, Choice, Choices, ColorRule, Compare, Condition,
    ConditionOp, CrossFilter, Dashboard, DataSource, Page, ParamKind, ParamValue, Parameter, Place,
    RuleColor, RuleKind, Selection, SourceRef, Theme as RuleTheme, Tile, TimeRange, TimeUnit,
    ValueType, Visual, new_id,
};

use super::board::{Board, Lists, Target, tile_name};
use super::view::{dim, page_name};
use crate::localization;
use crate::theme::Theme;

type Change = Rc<dyn Fn(&mut Board, &mut Context<Board>)>;

/// One entry of a drop-down: its text, whether it is the current one, and
/// what choosing it does.
struct Pick {
    label: String,
    current: bool,
    choose: Change,
}

impl Pick {
    fn new(
        label: String,
        current: bool,
        choose: impl Fn(&mut Board, &mut Context<Board>) + 'static,
    ) -> Self {
        Self {
            label,
            current,
            choose: Rc::new(choose),
        }
    }
}

fn row(label: String, control: impl IntoElement) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .child(dim(label))
        .child(control)
}

fn heading(text: String) -> Div {
    div()
        .pt(px(Theme::scaled(6.0)))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .child(text)
}

fn buttons() -> Div {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .gap(px(Theme::scaled(6.0)))
}

fn blank_is_none(text: String) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// Names separated by commas.
fn names(text: &str) -> Vec<String> {
    text.split(',')
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_string)
        .collect()
}

fn numbers(text: &str) -> Vec<f64> {
    text.split(';').filter_map(decimal).collect()
}

/// A typed number. "inf" and "nan" also parse, but no file can hold them and
/// nothing can be compared with them.
pub(super) fn decimal(text: &str) -> Option<f64> {
    localization::parse_decimal(text).filter(|n| n.is_finite())
}

fn number_text(value: Option<f64>) -> String {
    value.map(|v| v.to_string()).unwrap_or_default()
}

/// Fixed values, one a line, as `value` or `value = label`.
pub(super) fn parse_choices(text: &str) -> Vec<Choice> {
    text.lines()
        .filter_map(|line| {
            let (value, label) = match line.split_once(" = ") {
                Some((value, label)) => (value, blank_is_none(label.to_string())),
                None => (line, None),
            };
            blank_is_none(value.to_string()).map(|value| Choice { value, label })
        })
        .collect()
}

pub(super) fn choices_text(choices: &[Choice]) -> String {
    let lines: Vec<String> = choices
        .iter()
        .map(|c| match &c.label {
            Some(label) => format!("{} = {label}", c.value),
            None => c.value.clone(),
        })
        .collect();
    lines.join("\n")
}

pub(super) fn visual_label(visual: Visual) -> String {
    localization::text(match visual {
        Visual::Table => "kusto_studio.dashboards.visual.table",
        Visual::Stat => "kusto_studio.dashboards.visual.stat",
        Visual::MultiStat => "kusto_studio.dashboards.visual.multi_stat",
        Visual::Markdown => "kusto_studio.dashboards.visual.markdown",
        Visual::TimeChart => "kusto_studio.dashboards.visual.time_chart",
        Visual::Line => "kusto_studio.dashboards.visual.line",
        Visual::Area => "kusto_studio.dashboards.visual.area",
        Visual::StackedArea => "kusto_studio.dashboards.visual.stacked_area",
        Visual::Column => "kusto_studio.dashboards.visual.column",
        Visual::StackedColumn => "kusto_studio.dashboards.visual.stacked_column",
        Visual::Bar => "kusto_studio.dashboards.visual.bar",
        Visual::StackedBar => "kusto_studio.dashboards.visual.stacked_bar",
        Visual::Scatter => "kusto_studio.dashboards.visual.scatter",
        Visual::Pie => "kusto_studio.dashboards.visual.pie",
        Visual::Donut => "kusto_studio.dashboards.visual.donut",
        Visual::Heatmap => "kusto_studio.dashboards.visual.heatmap",
        Visual::Funnel => "kusto_studio.dashboards.visual.funnel",
    })
}

fn color_label(color: Option<RuleColor>) -> String {
    localization::text(match color {
        None => "kusto_studio.dashboards.rule.no_color",
        Some(RuleColor::Red) => "kusto_studio.dashboards.rule.red",
        Some(RuleColor::Yellow) => "kusto_studio.dashboards.rule.yellow",
        Some(RuleColor::Green) => "kusto_studio.dashboards.rule.green",
        Some(RuleColor::Blue) => "kusto_studio.dashboards.rule.blue",
    })
}

const THEMES: [RuleTheme; 6] = [
    RuleTheme::TrafficLights,
    RuleTheme::Cold,
    RuleTheme::Warm,
    RuleTheme::Blue,
    RuleTheme::Red,
    RuleTheme::Yellow,
];

fn theme_label(theme: RuleTheme) -> String {
    localization::text(match theme {
        RuleTheme::TrafficLights => "kusto_studio.dashboards.rule.traffic_lights",
        RuleTheme::Cold => "kusto_studio.dashboards.rule.cold",
        RuleTheme::Warm => "kusto_studio.dashboards.rule.warm",
        RuleTheme::Blue => "kusto_studio.dashboards.rule.blue_theme",
        RuleTheme::Red => "kusto_studio.dashboards.rule.red_theme",
        RuleTheme::Yellow => "kusto_studio.dashboards.rule.yellow_theme",
    })
}

/// A variable name no other filter or base query has.
fn free_variable(doc: &Dashboard, stem: &str) -> String {
    let taken = |name: &str| {
        doc.parameters.iter().any(|p| p.variables().contains(&name))
            || doc.base_queries.iter().any(|b| b.variable == name)
    };
    if !taken(stem) {
        return stem.to_string();
    }
    (2..)
        .map(|n| format!("{stem}{n}"))
        .find(|name| !taken(name))
        .unwrap_or_default()
}

/// Change the filter `id`, if it is still there.
fn with_filter(doc: &mut Dashboard, id: &str, change: impl FnOnce(&mut Parameter)) {
    if let Some(parameter) = doc.parameters.iter_mut().find(|p| p.id == id) {
        change(parameter);
    }
}

fn with_rule(tile: &mut Tile, id: &str, change: impl FnOnce(&mut ColorRule)) {
    if let Some(rule) = tile.color_rules.iter_mut().find(|r| r.id == id) {
        change(rule);
    }
}

fn first_condition(rule: &mut ColorRule, change: impl FnOnce(&mut Condition)) {
    if let RuleKind::Condition { conditions, .. } = &mut rule.kind {
        if conditions.is_empty() {
            conditions.push(Condition::default());
        }
        change(&mut conditions[0]);
    }
}

impl Board {
    pub(super) fn editor(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let target = self.target.clone();
        let body = match &target {
            Target::Board => None,
            Target::Tile(id) => self
                .doc
                .tile(id)
                .cloned()
                .map(|tile| self.tile_editor(&tile, window, cx)),
            Target::Filter(id) => self
                .doc
                .parameter(id)
                .cloned()
                .map(|p| self.filter_editor(&p, window, cx)),
            Target::Source(id) => self
                .doc
                .source(id)
                .cloned()
                .map(|source| self.source_editor(&source, window, cx)),
            Target::Base(id) => self
                .doc
                .base_queries
                .iter()
                .find(|b| b.id == *id)
                .cloned()
                .map(|base| self.base_editor(&base, window, cx)),
        };
        let back = body.is_some().then(|| {
            Button::new("kusto-dashboard-edit-back")
                .small()
                .outline()
                .label(localization::text(
                    "kusto_studio.dashboards.edit.back_button",
                ))
                .on_click(cx.listener(|this, _, _, cx| this.select(Target::Board, cx)))
        });
        let body = body.unwrap_or_else(|| self.board_editor(window, cx));
        div()
            .id("kusto-dashboard-editor")
            .w(px(s(330.0)))
            .flex_none()
            .h_full()
            .overflow_y_scroll()
            .border_l_1()
            .border_color(Theme::border())
            .p(px(s(12.0)))
            .flex()
            .flex_col()
            .gap(px(s(8.0)))
            .children(back.map(|b| div().flex().flex_row().child(b)))
            .child(body)
            .into_any_element()
    }

    // ---- Rows ---------------------------------------------------------

    /// A text field that writes into the document as it is typed.
    fn text(
        &mut self,
        key: &str,
        label: String,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
        set: impl Fn(&mut Dashboard, String) + 'static,
    ) -> Div {
        let state = self.line(key, value, window, cx, move |this, text, done, cx| {
            if !done {
                this.edit(cx, |doc| set(doc, text));
            }
        });
        row(label, Input::new(&state).small())
    }

    /// [`Self::text`] for one tile.
    #[allow(clippy::too_many_arguments)]
    fn tile_text(
        &mut self,
        tile: &str,
        key: &str,
        label: String,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
        set: impl Fn(&mut Tile, String) + 'static,
    ) -> Div {
        let id = tile.to_string();
        self.text(key, label, value, window, cx, move |doc, text| {
            if let Some(tile) = doc.tile_mut(&id) {
                set(tile, text);
            }
        })
    }

    fn query(
        &mut self,
        key: &str,
        label: String,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
        set: impl Fn(&mut Dashboard, String) + 'static,
    ) -> Div {
        let state = self.code(key, value, window, cx, move |this, text, cx| {
            this.edit(cx, |doc| set(doc, text));
        });
        row(
            label,
            Textarea::new(&state)
                .font_family(Theme::editor_font_family())
                .h(px(Theme::scaled(170.0))),
        )
    }

    fn pick(&self, key: &str, label: String, options: Vec<Pick>, cx: &mut Context<Self>) -> Div {
        let current = options.iter().find(|o| o.current).map(|o| o.label.clone());
        let board = cx.entity().downgrade();
        let button = Button::new(gpui::ElementId::Name(format!("pick-{key}").into()))
            .small()
            .outline()
            .dropdown_caret(true)
            .label(current.clone().unwrap_or_else(|| label.clone()))
            .dropdown_menu(move |mut menu, _, _| {
                for option in &options {
                    let (board, choose) = (board.clone(), option.choose.clone());
                    menu = menu.item(
                        PopupMenuItem::new(option.label.clone())
                            .checked(option.current)
                            .on_click(move |_, _, app| {
                                let _ = board.update(app, |this, cx| choose(this, cx));
                            }),
                    );
                }
                menu
            });
        let button = div().flex().flex_row().child(button);
        // With nothing chosen, the button itself carries the label.
        if current.is_none() {
            return button;
        }
        row(label, button)
    }

    fn check(
        &self,
        key: &str,
        label: String,
        checked: bool,
        cx: &mut Context<Self>,
        set: impl Fn(&mut Dashboard, bool) + 'static,
    ) -> Checkbox {
        Checkbox::new(gpui::ElementId::Name(format!("check-{key}").into()))
            .checked(checked)
            .label(label)
            .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                this.edit(cx, |doc| set(doc, *checked));
            }))
    }

    fn action(
        &self,
        key: &str,
        label: String,
        cx: &mut Context<Self>,
        act: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> Button {
        Button::new(gpui::ElementId::Name(format!("action-{key}").into()))
            .small()
            .outline()
            .label(label)
            .on_click(cx.listener(move |this, _, _, cx| act(this, cx)))
    }

    fn sources(
        &self,
        key: &str,
        current: &SourceRef,
        cx: &mut Context<Self>,
        set: impl Fn(&mut Dashboard, SourceRef) + 'static,
    ) -> Option<Div> {
        let mut offered = vec![(
            localization::text("kusto_studio.dashboards.edit.this_connection"),
            SourceRef::Connection,
        )];
        for source in &self.doc.sources {
            offered.push((
                source.name.clone(),
                SourceRef::Source {
                    id: source.id.clone(),
                },
            ));
        }
        for parameter in &self.doc.parameters {
            if matches!(parameter.kind, ParamKind::DataSource { .. }) {
                offered.push((
                    localization::format(
                        "kusto_studio.dashboards.edit.source_from_filter",
                        &[("name", &parameter.label)],
                    ),
                    SourceRef::Parameter {
                        id: parameter.id.clone(),
                    },
                ));
            }
        }
        if offered.len() < 2 && *current == SourceRef::Connection {
            return None;
        }
        let set = Rc::new(set);
        let options = offered
            .into_iter()
            .map(|(label, source)| {
                let set = set.clone();
                Pick::new(label, source == *current, move |this, cx| {
                    let source = source.clone();
                    this.edit(cx, |doc| set(doc, source));
                })
            })
            .collect();
        Some(self.pick(
            key,
            localization::text("kusto_studio.dashboards.edit.source_label"),
            options,
            cx,
        ))
    }

    // ---- The dashboard ------------------------------------------------

    fn board_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let mut out = div().flex().flex_col().gap(px(s(8.0)));
        let title = self.doc.title.clone();
        out = out.child(self.text(
            "board/title",
            title_label(),
            &title,
            window,
            cx,
            |doc, text| doc.title = text,
        ));

        out = out.child(heading(localization::text(
            "kusto_studio.dashboards.edit.add_heading",
        )));
        let add = |visual: Visual| {
            move |this: &mut Self, cx: &mut Context<Self>| {
                let tile = Tile::new(this.page.clone(), visual);
                let id = tile.id.clone();
                this.edit(cx, |doc| doc.add_tile(tile));
                this.select(Target::Tile(id), cx);
            }
        };
        let mut offered = buttons();
        for visual in [
            Visual::TimeChart,
            Visual::Column,
            Visual::Table,
            Visual::Stat,
            Visual::Markdown,
        ] {
            offered = offered.child(self.action(
                &format!("add-{visual:?}"),
                visual_label(visual),
                cx,
                add(visual),
            ));
        }
        out = out.child(offered);

        out = out.child(heading(localization::text(
            "kusto_studio.dashboards.edit.filters_heading",
        )));
        let filters: Vec<(String, String)> = self
            .doc
            .parameters
            .iter()
            .map(|p| (p.id.clone(), p.label.clone()))
            .collect();
        let mut listed = buttons();
        for (id, label) in filters {
            listed = listed.child(self.action(
                &format!("filter-{id}"),
                label,
                cx,
                move |this, cx| this.select(Target::Filter(id.clone()), cx),
            ));
        }
        out = out.child(listed).child(self.add_filter(cx));

        out = out.child(heading(localization::text(
            "kusto_studio.dashboards.edit.pages_heading",
        )));
        let pages = self.doc.pages.clone();
        for (i, page) in pages.iter().enumerate() {
            let id = page.id.clone();
            out = out.child(self.text(
                &format!("page/{id}"),
                page_name("", i),
                &page.name,
                window,
                cx,
                move |doc, text| {
                    if let Some(page) = doc.pages.iter_mut().find(|p| p.id == id) {
                        page.name = text;
                    }
                },
            ));
        }
        let mut page_buttons = buttons().child(self.action(
            "add-page",
            localization::text("kusto_studio.dashboards.edit.add_page_button"),
            cx,
            |this, cx| {
                let page = Page {
                    id: new_id(),
                    name: String::new(),
                };
                let id = page.id.clone();
                this.edit(cx, |doc| doc.pages.push(page));
                this.show_page(id, cx);
            },
        ));
        let empty = !self.doc.tiles.iter().any(|t| t.page == self.page);
        if pages.len() > 1 && empty {
            page_buttons = page_buttons.child(self.action(
                "remove-page",
                localization::text("kusto_studio.dashboards.edit.remove_page_button"),
                cx,
                |this, cx| {
                    let id = this.page.clone();
                    this.edit(cx, |doc| doc.remove_page(&id));
                    this.run_needed(cx);
                },
            ));
        }
        out = out.child(page_buttons);

        out = out.child(heading(localization::text(
            "kusto_studio.dashboards.edit.sources_heading",
        )));
        let sources: Vec<(String, String)> = self
            .doc
            .sources
            .iter()
            .map(|s| (s.id.clone(), s.name.clone()))
            .collect();
        let mut listed = buttons();
        for (id, name) in sources {
            listed = listed.child(self.action(
                &format!("source-{id}"),
                name,
                cx,
                move |this, cx| this.select(Target::Source(id.clone()), cx),
            ));
        }
        out = out.child(listed.child(self.action(
            "add-source",
            localization::text("kusto_studio.dashboards.edit.add_source_button"),
            cx,
            |this, cx| {
                let source = DataSource {
                    id: new_id(),
                    name: this.ctx.database(),
                    cluster: None,
                    database: Some(this.ctx.database()),
                };
                let id = source.id.clone();
                this.edit(cx, |doc| doc.sources.push(source));
                this.select(Target::Source(id), cx);
            },
        )));

        out = out.child(heading(localization::text(
            "kusto_studio.dashboards.edit.base_heading",
        )));
        let bases: Vec<(String, String)> = self
            .doc
            .base_queries
            .iter()
            .map(|b| (b.id.clone(), b.variable.clone()))
            .collect();
        let mut listed = buttons();
        for (id, variable) in bases {
            listed = listed.child(self.action(
                &format!("base-{id}"),
                variable,
                cx,
                move |this, cx| this.select(Target::Base(id.clone()), cx),
            ));
        }
        out.child(listed.child(self.action(
            "add-base",
            localization::text("kusto_studio.dashboards.edit.add_base_button"),
            cx,
            |this, cx| {
                let base = BaseQuery {
                    id: new_id(),
                    variable: free_variable(&this.doc, "_base"),
                    query: String::new(),
                };
                let id = base.id.clone();
                this.edit(cx, |doc| doc.base_queries.push(base));
                this.select(Target::Base(id), cx);
            },
        )))
        .into_any_element()
    }

    fn add_filter(&self, cx: &mut Context<Self>) -> Div {
        let add = |label: String, make: fn(&Board) -> ParamKind| {
            let name = label.clone();
            Pick::new(label, false, move |this, cx| {
                let parameter = Parameter {
                    id: new_id(),
                    label: name.clone(),
                    description: String::new(),
                    pages: None,
                    kind: make(this),
                };
                let id = parameter.id.clone();
                this.edit(cx, |doc| doc.parameters.push(parameter));
                this.select(Target::Filter(id), cx);
            })
        };
        let options = vec![
            add(
                localization::text("kusto_studio.dashboards.edit.time_filter"),
                |this| ParamKind::TimeRange {
                    begin: free_variable(&this.doc, "_startTime"),
                    end: free_variable(&this.doc, "_endTime"),
                    default: TimeRange::Last {
                        count: 1,
                        unit: TimeUnit::Days,
                    },
                },
            ),
            add(
                localization::text("kusto_studio.dashboards.edit.text_filter"),
                |this| ParamKind::FreeText {
                    variable: free_variable(&this.doc, "_text"),
                    value_type: ValueType::String,
                    default: String::new(),
                },
            ),
            add(
                localization::text("kusto_studio.dashboards.edit.list_filter"),
                |this| select_kind(this, Choices::Fixed { values: Vec::new() }),
            ),
            add(
                localization::text("kusto_studio.dashboards.edit.query_filter"),
                |this| {
                    select_kind(
                        this,
                        Choices::Query {
                            query: String::new(),
                            source: SourceRef::Connection,
                            value_column: None,
                            label_column: None,
                        },
                    )
                },
            ),
            add(
                localization::text("kusto_studio.dashboards.edit.source_filter"),
                |this| ParamKind::DataSource {
                    default: this
                        .doc
                        .sources
                        .first()
                        .map(|s| s.id.clone())
                        .unwrap_or_default(),
                },
            ),
        ];
        self.pick(
            "add-filter",
            localization::text("kusto_studio.dashboards.edit.add_filter_label"),
            options,
            cx,
        )
    }

    // ---- A tile -------------------------------------------------------

    fn tile_editor(
        &mut self,
        tile: &Tile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let s = Theme::scaled;
        let id = tile.id.clone();
        let o = &tile.options;
        let mut out = div().flex().flex_col().gap(px(s(8.0)));
        out = out.child(self.tile_text(
            &id,
            "tile/title",
            title_label(),
            &tile.title,
            window,
            cx,
            |tile, text| tile.title = text,
        ));
        let visuals = Visual::ALL
            .into_iter()
            .map(|visual| {
                let id = id.clone();
                Pick::new(
                    visual_label(visual),
                    visual == tile.visual,
                    move |this, cx| {
                        this.edit(cx, |doc| {
                            if let Some(tile) = doc.tile_mut(&id) {
                                tile.visual = visual;
                            }
                        });
                        this.run_needed(cx);
                    },
                )
            })
            .collect();
        out = out.child(self.pick(
            "tile-visual",
            localization::text("kusto_studio.dashboards.edit.visual_label"),
            visuals,
            cx,
        ));
        let body = {
            let id = id.clone();
            self.query(
                "tile/text",
                localization::text(if tile.visual.has_query() {
                    "kusto_studio.dashboards.edit.query_label"
                } else {
                    "kusto_studio.dashboards.edit.markdown_label"
                }),
                &tile.text,
                window,
                cx,
                move |doc, text| {
                    if let Some(tile) = doc.tile_mut(&id) {
                        tile.text = text;
                    }
                },
            )
        };
        out = out.child(body);
        if tile.visual.has_query() {
            let source_id = id.clone();
            out =
                out.children(
                    self.sources("tile-source", &tile.source, cx, move |doc, source| {
                        if let Some(tile) = doc.tile_mut(&source_id) {
                            tile.source = source;
                        }
                    }),
                );
            let (run, open) = (id.clone(), id.clone());
            out = out.child(
                buttons()
                    .child(self.action(
                        "tile-run",
                        localization::text("kusto_studio.dashboards.edit.run_query_button"),
                        cx,
                        move |this, cx| this.refresh_tile(&run, cx),
                    ))
                    .child(self.action(
                        "tile-open",
                        localization::text("kusto_studio.dashboards.edit.open_query_button"),
                        cx,
                        move |this, cx| this.open_query(&open, cx),
                    )),
            );
        }
        out = out.child(self.tile_text(
            &id,
            "tile/description",
            description_label(),
            &tile.description,
            window,
            cx,
            |tile, text| tile.description = text,
        ));
        let hide = id.clone();
        out = out.child(self.check(
            "tile-hide-title",
            localization::text("kusto_studio.dashboards.edit.hide_title_check"),
            tile.hide_title,
            cx,
            move |doc, checked| {
                if let Some(tile) = doc.tile_mut(&hide) {
                    tile.hide_title = checked;
                }
            },
        ));
        out = out.child(self.place_editor(tile, cx));

        if tile.visual.is_chart() {
            out = out
                .child(heading(localization::text(
                    "kusto_studio.dashboards.edit.chart_heading",
                )))
                .child(dim(localization::text(
                    "kusto_studio.dashboards.edit.chart_hint",
                )))
                .child(self.tile_text(
                    &id,
                    "tile/x",
                    localization::text("kusto_studio.dashboards.edit.x_label"),
                    o.x.as_deref().unwrap_or_default(),
                    window,
                    cx,
                    |tile, text| tile.options.x = blank_is_none(text),
                ))
                .child(self.tile_text(
                    &id,
                    "tile/y",
                    localization::text("kusto_studio.dashboards.edit.y_label"),
                    &o.y.join(", "),
                    window,
                    cx,
                    |tile, text| tile.options.y = names(&text),
                ))
                .child(self.tile_text(
                    &id,
                    "tile/series",
                    localization::text("kusto_studio.dashboards.edit.series_label"),
                    o.series.as_deref().unwrap_or_default(),
                    window,
                    cx,
                    |tile, text| tile.options.series = blank_is_none(text),
                ))
                .child(self.tile_text(
                    &id,
                    "tile/x-title",
                    localization::text("kusto_studio.dashboards.edit.x_title_label"),
                    o.x_title.as_deref().unwrap_or_default(),
                    window,
                    cx,
                    |tile, text| tile.options.x_title = blank_is_none(text),
                ))
                .child(self.tile_text(
                    &id,
                    "tile/y-title",
                    localization::text("kusto_studio.dashboards.edit.y_title_label"),
                    o.y_title.as_deref().unwrap_or_default(),
                    window,
                    cx,
                    |tile, text| tile.options.y_title = blank_is_none(text),
                ))
                .child(self.tile_text(
                    &id,
                    "tile/y-min",
                    localization::text("kusto_studio.dashboards.edit.y_min_label"),
                    &number_text(o.y_min),
                    window,
                    cx,
                    |tile, text| tile.options.y_min = decimal(&text),
                ))
                .child(self.tile_text(
                    &id,
                    "tile/y-max",
                    localization::text("kusto_studio.dashboards.edit.y_max_label"),
                    &number_text(o.y_max),
                    window,
                    cx,
                    |tile, text| tile.options.y_max = decimal(&text),
                ))
                .child(
                    self.tile_text(
                        &id,
                        "tile/lines",
                        localization::text("kusto_studio.dashboards.edit.lines_label"),
                        &o.lines
                            .iter()
                            .map(f64::to_string)
                            .collect::<Vec<_>>()
                            .join("; "),
                        window,
                        cx,
                        |tile, text| tile.options.lines = numbers(&text),
                    ),
                );
            let legend = id.clone();
            out = out.child(self.check(
                "tile-legend",
                localization::text("kusto_studio.dashboards.edit.hide_legend_check"),
                o.hide_legend,
                cx,
                move |doc, checked| {
                    if let Some(tile) = doc.tile_mut(&legend) {
                        tile.options.hide_legend = checked;
                    }
                },
            ));
        }
        if matches!(
            tile.visual,
            Visual::Stat | Visual::MultiStat | Visual::Heatmap
        ) {
            out = out.child(self.tile_text(
                &id,
                "tile/value",
                localization::text("kusto_studio.dashboards.edit.value_label"),
                o.value.as_deref().unwrap_or_default(),
                window,
                cx,
                |tile, text| tile.options.value = blank_is_none(text),
            ));
        }
        if tile.visual == Visual::MultiStat {
            out = out.child(self.tile_text(
                &id,
                "tile/label",
                localization::text("kusto_studio.dashboards.edit.label_label"),
                o.label.as_deref().unwrap_or_default(),
                window,
                cx,
                |tile, text| tile.options.label = blank_is_none(text),
            ));
        }
        if matches!(
            tile.visual,
            Visual::Table | Visual::Stat | Visual::MultiStat
        ) {
            out = out.child(self.rules_editor(tile, window, cx));
        }
        if tile.visual.has_query() {
            if !matches!(tile.visual, Visual::Stat | Visual::MultiStat) {
                out = out.child(self.clicks_editor(tile, window, cx));
            }
            out = out
                .child(self.alert_editor(tile, window, cx))
                .child(self.schedule_editor(&id, cx));
        }
        let (copy, gone) = (id.clone(), id.clone());
        out.child(heading(localization::text(
            "kusto_studio.dashboards.edit.tile_heading",
        )))
        .child(
            buttons()
                .child(self.action(
                    "tile-copy",
                    localization::text("kusto_studio.dashboards.edit.duplicate_tile_button"),
                    cx,
                    move |this, cx| {
                        let Some(mut tile) = this.doc.tile(&copy).cloned() else {
                            return;
                        };
                        tile.id = new_id();
                        let id = tile.id.clone();
                        this.edit(cx, |doc| doc.add_tile(tile));
                        this.select(Target::Tile(id), cx);
                        this.run_needed(cx);
                    },
                ))
                .child(self.action(
                    "tile-remove",
                    localization::text("kusto_studio.dashboards.edit.remove_tile_button"),
                    cx,
                    move |this, cx| {
                        this.edit(cx, |doc| doc.tiles.retain(|t| t.id != gone));
                        this.runs.remove(&gone);
                        this.select(Target::Board, cx);
                    },
                )),
        )
        .into_any_element()
    }

    /// Move and size without a mouse.
    fn place_editor(&self, tile: &Tile, cx: &mut Context<Self>) -> Div {
        let at = tile.place;
        let to = |place: Place| {
            let id = tile.id.clone();
            move |this: &mut Self, cx: &mut Context<Self>| {
                this.edit(cx, |doc| doc.set_place(&id, place));
            }
        };
        let left = Place {
            x: at.x.saturating_sub(1),
            ..at
        };
        let right = Place { x: at.x + 1, ..at };
        let up = Place {
            y: at.y.saturating_sub(1),
            ..at
        };
        let down = Place { y: at.y + 1, ..at };
        let narrower = Place {
            width: at.width.saturating_sub(1).max(1),
            ..at
        };
        let wider = Place {
            width: at.width + 1,
            ..at
        };
        let shorter = Place {
            height: at.height.saturating_sub(1).max(1),
            ..at
        };
        let taller = Place {
            height: at.height + 1,
            ..at
        };
        let steps = [
            (
                "left",
                localization::text("kusto_studio.dashboards.edit.left_button"),
                left,
            ),
            (
                "right",
                localization::text("kusto_studio.dashboards.edit.right_button"),
                right,
            ),
            (
                "up",
                localization::text("kusto_studio.dashboards.edit.up_button"),
                up,
            ),
            (
                "down",
                localization::text("kusto_studio.dashboards.edit.down_button"),
                down,
            ),
            (
                "narrower",
                localization::text("kusto_studio.dashboards.edit.narrower_button"),
                narrower,
            ),
            (
                "wider",
                localization::text("kusto_studio.dashboards.edit.wider_button"),
                wider,
            ),
            (
                "shorter",
                localization::text("kusto_studio.dashboards.edit.shorter_button"),
                shorter,
            ),
            (
                "taller",
                localization::text("kusto_studio.dashboards.edit.taller_button"),
                taller,
            ),
        ];
        let mut out = buttons();
        for (key, label, place) in steps {
            out = out.child(self.action(key, label, cx, to(place)).xsmall());
        }
        row(
            localization::text("kusto_studio.dashboards.edit.place_label"),
            out,
        )
    }

    fn rules_editor(&mut self, tile: &Tile, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let s = Theme::scaled;
        let mut out = div()
            .flex()
            .flex_col()
            .gap(px(s(6.0)))
            .child(heading(localization::text(
                "kusto_studio.dashboards.rule.heading",
            )))
            .child(dim(localization::text("kusto_studio.dashboards.rule.hint")));
        for rule in &tile.color_rules {
            out = out.child(self.rule_editor(tile, rule, window, cx));
        }
        let add = |rule: fn() -> RuleKind| {
            let id = tile.id.clone();
            move |this: &mut Self, cx: &mut Context<Self>| {
                let rule = ColorRule {
                    id: new_id(),
                    name: String::new(),
                    apply: ApplyTo::Column(None),
                    kind: rule(),
                };
                this.edit(cx, |doc| {
                    if let Some(tile) = doc.tile_mut(&id) {
                        tile.color_rules.push(rule);
                    }
                });
            }
        };
        let mut actions = buttons().child(self.action(
            "rule-condition",
            localization::text("kusto_studio.dashboards.rule.add_condition_button"),
            cx,
            add(|| RuleKind::Condition {
                any: false,
                conditions: vec![Condition::default()],
                color: Some(RuleColor::Red),
                bold: true,
                tag: String::new(),
            }),
        ));
        if tile.visual == Visual::Table {
            actions = actions.child(self.action(
                "rule-value",
                localization::text("kusto_studio.dashboards.rule.add_value_button"),
                cx,
                add(|| RuleKind::Value {
                    column: None,
                    theme: RuleTheme::TrafficLights,
                    min: None,
                    max: None,
                    reverse: false,
                }),
            ));
        }
        out.child(actions)
    }

    fn rule_editor(
        &mut self,
        tile: &Tile,
        rule: &ColorRule,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let s = Theme::scaled;
        let id = tile.id.clone();
        let key = |part: &str| format!("rule/{}/{part}", rule.id);
        let on_rule = |change: fn(&mut ColorRule, String)| {
            let rule = rule.id.clone();
            move |tile: &mut Tile, text: String| {
                with_rule(tile, &rule, |r| change(r, text));
            }
        };
        let choose = |change: Rc<dyn Fn(&mut ColorRule)>| {
            let (tile, rule) = (id.clone(), rule.id.clone());
            move |this: &mut Self, cx: &mut Context<Self>| {
                this.edit(cx, |doc| {
                    if let Some(tile) = doc.tile_mut(&tile) {
                        with_rule(tile, &rule, |r| change(r));
                    }
                });
            }
        };
        let mut out = div()
            .p(px(s(8.0)))
            .rounded(px(s(5.0)))
            .border_1()
            .border_color(Theme::border())
            .flex()
            .flex_col()
            .gap(px(s(6.0)));
        match &rule.kind {
            RuleKind::Condition {
                conditions,
                color,
                bold,
                tag,
                ..
            } => {
                let condition = conditions.first().cloned().unwrap_or_default();
                out = out.child(self.tile_text(
                    &id,
                    &key("column"),
                    localization::text("kusto_studio.dashboards.rule.column_label"),
                    condition.column.as_deref().unwrap_or_default(),
                    window,
                    cx,
                    on_rule(|r, text| first_condition(r, |c| c.column = blank_is_none(text))),
                ));
                let operators = ConditionOp::ALL
                    .into_iter()
                    .map(|op| {
                        let label = if op == ConditionOp::Between {
                            localization::text("kusto_studio.dashboards.rule.between")
                        } else {
                            op.symbol().to_string()
                        };
                        Pick::new(
                            label,
                            op == condition.op,
                            choose(Rc::new(move |r| first_condition(r, |c| c.op = op))),
                        )
                    })
                    .collect();
                out = out
                    .child(self.pick(
                        &key("op"),
                        localization::text("kusto_studio.dashboards.rule.compare_label"),
                        operators,
                        cx,
                    ))
                    .child(self.tile_text(
                        &id,
                        &key("value"),
                        localization::text("kusto_studio.dashboards.rule.value_label"),
                        condition.values.first().map_or("", String::as_str),
                        window,
                        cx,
                        on_rule(|r, text| first_condition(r, |c| set_value(c, 0, text))),
                    ));
                if condition.op == ConditionOp::Between {
                    out = out.child(self.tile_text(
                        &id,
                        &key("last"),
                        localization::text("kusto_studio.dashboards.rule.last_label"),
                        condition.values.get(1).map_or("", String::as_str),
                        window,
                        cx,
                        on_rule(|r, text| first_condition(r, |c| set_value(c, 1, text))),
                    ));
                }
                if conditions.len() > 1 {
                    out = out.child(dim(localization::format(
                        "kusto_studio.dashboards.rule.more_conditions",
                        &[("count", localization::count(conditions.len() - 1))],
                    )));
                }
                let colors = [None]
                    .into_iter()
                    .chain(RuleColor::ALL.map(Some))
                    .map(|c| {
                        Pick::new(
                            color_label(c),
                            c == *color,
                            choose(Rc::new(move |r| {
                                if let RuleKind::Condition { color, .. } = &mut r.kind {
                                    *color = c;
                                }
                            })),
                        )
                    })
                    .collect();
                out = out
                    .child(self.pick(
                        &key("color"),
                        localization::text("kusto_studio.dashboards.rule.color_label"),
                        colors,
                        cx,
                    ))
                    .child(self.rule_check(
                        &id,
                        &rule.id,
                        "bold",
                        localization::text("kusto_studio.dashboards.rule.bold_check"),
                        *bold,
                        cx,
                        |r, checked| {
                            if let RuleKind::Condition { bold, .. } = &mut r.kind {
                                *bold = checked;
                            }
                        },
                    ))
                    .child(self.tile_text(
                        &id,
                        &key("tag"),
                        localization::text("kusto_studio.dashboards.rule.tag_label"),
                        tag,
                        window,
                        cx,
                        on_rule(|r, text| {
                            if let RuleKind::Condition { tag, .. } = &mut r.kind {
                                *tag = text;
                            }
                        }),
                    ));
                if tile.visual == Visual::Table {
                    out = out.child(self.rule_check(
                        &id,
                        &rule.id,
                        "row",
                        localization::text("kusto_studio.dashboards.rule.row_check"),
                        rule.apply == ApplyTo::Row,
                        cx,
                        |r, checked| {
                            r.apply = if checked {
                                ApplyTo::Row
                            } else {
                                ApplyTo::Column(None)
                            };
                        },
                    ));
                }
            }
            RuleKind::Value {
                column,
                theme,
                min,
                max,
                reverse,
            } => {
                let themes = THEMES
                    .into_iter()
                    .map(|t| {
                        Pick::new(
                            theme_label(t),
                            t == *theme,
                            choose(Rc::new(move |r| {
                                if let RuleKind::Value { theme, .. } = &mut r.kind {
                                    *theme = t;
                                }
                            })),
                        )
                    })
                    .collect();
                out = out
                    .child(self.tile_text(
                        &id,
                        &key("column"),
                        localization::text("kusto_studio.dashboards.rule.column_label"),
                        column.as_deref().unwrap_or_default(),
                        window,
                        cx,
                        on_rule(|r, text| {
                            let name = blank_is_none(text);
                            r.apply = ApplyTo::Column(name.clone());
                            if let RuleKind::Value { column, .. } = &mut r.kind {
                                *column = name;
                            }
                        }),
                    ))
                    .child(self.pick(
                        &key("theme"),
                        localization::text("kusto_studio.dashboards.rule.theme_label"),
                        themes,
                        cx,
                    ))
                    .child(self.tile_text(
                        &id,
                        &key("min"),
                        localization::text("kusto_studio.dashboards.rule.min_label"),
                        &number_text(*min),
                        window,
                        cx,
                        on_rule(|r, text| {
                            if let RuleKind::Value { min, .. } = &mut r.kind {
                                *min = decimal(&text);
                            }
                        }),
                    ))
                    .child(self.tile_text(
                        &id,
                        &key("max"),
                        localization::text("kusto_studio.dashboards.rule.max_label"),
                        &number_text(*max),
                        window,
                        cx,
                        on_rule(|r, text| {
                            if let RuleKind::Value { max, .. } = &mut r.kind {
                                *max = decimal(&text);
                            }
                        }),
                    ))
                    .child(self.rule_check(
                        &id,
                        &rule.id,
                        "reverse",
                        localization::text("kusto_studio.dashboards.rule.reverse_check"),
                        *reverse,
                        cx,
                        |r, checked| {
                            if let RuleKind::Value { reverse, .. } = &mut r.kind {
                                *reverse = checked;
                            }
                        },
                    ));
            }
        }
        let gone = rule.id.clone();
        out.child(buttons().child(self.action(
            &key("remove"),
            localization::text("kusto_studio.dashboards.rule.remove_button"),
            cx,
            move |this, cx| {
                this.edit(cx, |doc| {
                    if let Some(tile) = doc.tile_mut(&id) {
                        tile.color_rules.retain(|r| r.id != gone);
                    }
                });
            },
        )))
    }

    #[allow(clippy::too_many_arguments)]
    fn rule_check(
        &self,
        tile: &str,
        rule: &str,
        part: &str,
        label: String,
        checked: bool,
        cx: &mut Context<Self>,
        set: fn(&mut ColorRule, bool),
    ) -> Checkbox {
        let key = format!("rule/{rule}/{part}");
        let (tile, rule) = (tile.to_string(), rule.to_string());
        self.check(&key, label, checked, cx, move |doc, checked| {
            if let Some(tile) = doc.tile_mut(&tile) {
                with_rule(tile, &rule, |r| set(r, checked));
            }
        })
    }

    /// Which filters a click on a value sets.
    fn clicks_editor(&mut self, tile: &Tile, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let settable: Vec<(String, String)> = self
            .doc
            .parameters
            .iter()
            .filter(|p| {
                matches!(
                    p.kind,
                    ParamKind::Select { .. } | ParamKind::FreeText { .. }
                )
            })
            .map(|p| (p.id.clone(), p.label.clone()))
            .collect();
        let mut out = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(6.0)))
            .child(heading(localization::text(
                "kusto_studio.dashboards.click.heading",
            )))
            .child(dim(localization::text(if tile.visual == Visual::Table {
                "kusto_studio.dashboards.click.table_hint"
            } else {
                "kusto_studio.dashboards.click.chart_hint"
            })));
        for (i, click) in tile.cross_filters.iter().enumerate() {
            let set = move |tile: &mut Tile, text: String| {
                if let Some(click) = tile.cross_filters.get_mut(i) {
                    click.column = text.trim().to_string();
                }
            };
            out = out.child(self.tile_text(
                &tile.id,
                &format!("click/{i}"),
                localization::text("kusto_studio.dashboards.click.column_label"),
                &click.column,
                window,
                cx,
                set,
            ));
            let filters = settable
                .iter()
                .map(|(filter, label)| {
                    let (tile, filter) = (tile.id.clone(), filter.clone());
                    Pick::new(label.clone(), filter == click.parameter, move |this, cx| {
                        this.edit(cx, |doc| {
                            if let Some(click) =
                                doc.tile_mut(&tile).and_then(|t| t.cross_filters.get_mut(i))
                            {
                                click.parameter = filter.clone();
                            }
                        });
                    })
                })
                .collect();
            let gone = tile.id.clone();
            out = out
                .child(self.pick(
                    &format!("click-filter-{i}"),
                    localization::text("kusto_studio.dashboards.click.filter_label"),
                    filters,
                    cx,
                ))
                .child(buttons().child(self.action(
                    &format!("click-remove-{i}"),
                    localization::text("kusto_studio.dashboards.click.remove_button"),
                    cx,
                    move |this, cx| {
                        // The fields are numbered, so they start over.
                        this.fields.retain(|key, _| !key.starts_with("click/"));
                        this.edit(cx, |doc| {
                            if let Some(tile) = doc.tile_mut(&gone)
                                && i < tile.cross_filters.len()
                            {
                                tile.cross_filters.remove(i);
                            }
                        });
                    },
                )));
        }
        let Some((first, _)) = settable.into_iter().next() else {
            return out.child(dim(localization::text(
                "kusto_studio.dashboards.click.no_filters",
            )));
        };
        let id = tile.id.clone();
        out.child(buttons().child(self.action(
            "click-add",
            localization::text("kusto_studio.dashboards.click.add_button"),
            cx,
            move |this, cx| {
                let click = CrossFilter {
                    column: String::new(),
                    parameter: first.clone(),
                };
                this.edit(cx, |doc| {
                    if let Some(tile) = doc.tile_mut(&id) {
                        tile.cross_filters.push(click);
                    }
                });
            },
        )))
    }

    fn alert_editor(&mut self, tile: &Tile, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let id = tile.id.clone();
        let mut out = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(6.0)))
            .child(heading(localization::text(
                "kusto_studio.dashboards.alert.heading",
            )))
            .child(dim(localization::text(
                "kusto_studio.dashboards.alert.hint",
            )));
        let on = id.clone();
        out = out.child(self.check(
            "tile-alert",
            localization::text("kusto_studio.dashboards.alert.on_check"),
            tile.alert.is_some(),
            cx,
            move |doc, checked| {
                if let Some(tile) = doc.tile_mut(&on) {
                    tile.alert = checked.then(Alert::default);
                }
            },
        ));
        let Some(alert) = &tile.alert else {
            return out;
        };
        let set = |change: Rc<dyn Fn(&mut Alert)>| {
            let id = id.clone();
            move |this: &mut Self, cx: &mut Context<Self>| {
                this.edit(cx, |doc| {
                    if let Some(alert) = doc.tile_mut(&id).and_then(|t| t.alert.as_mut()) {
                        change(alert);
                    }
                });
            }
        };
        let watched = [
            (
                AlertWatch::FirstRow,
                localization::text("kusto_studio.dashboards.alert.first_row"),
            ),
            (
                AlertWatch::AnyRow,
                localization::text("kusto_studio.dashboards.alert.any_row"),
            ),
            (
                AlertWatch::RowCount,
                localization::text("kusto_studio.dashboards.alert.row_count"),
            ),
        ]
        .into_iter()
        .map(|(watch, label)| {
            Pick::new(
                label,
                watch == alert.watch,
                set(Rc::new(move |a| a.watch = watch)),
            )
        })
        .collect();
        out = out.child(self.pick(
            "alert-watch",
            localization::text("kusto_studio.dashboards.alert.watch_label"),
            watched,
            cx,
        ));
        if alert.watch != AlertWatch::RowCount {
            out = out.child(self.tile_text(
                &id,
                "tile/alert-column",
                localization::text("kusto_studio.dashboards.alert.column_label"),
                alert.column.as_deref().unwrap_or_default(),
                window,
                cx,
                |tile, text| {
                    if let Some(alert) = &mut tile.alert {
                        alert.column = blank_is_none(text);
                    }
                },
            ));
        }
        let compares = Compare::ALL
            .into_iter()
            .map(|compare| {
                Pick::new(
                    compare.symbol().to_string(),
                    compare == alert.compare,
                    set(Rc::new(move |a| a.compare = compare)),
                )
            })
            .collect();
        out.child(self.pick(
            "alert-compare",
            localization::text("kusto_studio.dashboards.alert.compare_label"),
            compares,
            cx,
        ))
        .child(self.tile_text(
            &id,
            "tile/alert-limit",
            localization::text("kusto_studio.dashboards.alert.limit_label"),
            &alert.limit.to_string(),
            window,
            cx,
            |tile, text| {
                // Half-typed numbers leave the limit as it was.
                if let (Some(alert), Some(limit)) = (&mut tile.alert, decimal(&text)) {
                    alert.limit = limit;
                }
            },
        ))
    }

    // ---- A filter -----------------------------------------------------

    fn filter_editor(
        &mut self,
        parameter: &Parameter,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = parameter.id.clone();
        let on = |change: fn(&mut Parameter, String)| {
            let id = id.clone();
            move |doc: &mut Dashboard, text: String| {
                with_filter(doc, &id, |p| change(p, text));
            }
        };
        let mut out = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .child(self.text(
                "param/label",
                localization::text("kusto_studio.dashboards.edit.filter_name_label"),
                &parameter.label,
                window,
                cx,
                on(|p, text| p.label = text),
            ))
            .child(self.text(
                "param/description",
                description_label(),
                &parameter.description,
                window,
                cx,
                on(|p, text| p.description = text),
            ));
        match &parameter.kind {
            ParamKind::TimeRange { begin, end, .. } => {
                out = out
                    .child(self.text(
                        "param/begin",
                        localization::text("kusto_studio.dashboards.edit.begin_label"),
                        begin,
                        window,
                        cx,
                        on(|p, text| {
                            if let ParamKind::TimeRange { begin, .. } = &mut p.kind {
                                *begin = text.trim().to_string();
                            }
                        }),
                    ))
                    .child(self.text(
                        "param/end",
                        localization::text("kusto_studio.dashboards.edit.end_label"),
                        end,
                        window,
                        cx,
                        on(|p, text| {
                            if let ParamKind::TimeRange { end, .. } = &mut p.kind {
                                *end = text.trim().to_string();
                            }
                        }),
                    ));
            }
            ParamKind::FreeText { value_type, .. } => {
                out = out
                    .child(self.variable(parameter, window, cx))
                    .child(self.value_type(&id, *value_type, cx));
            }
            ParamKind::Select {
                value_type,
                multi,
                include_all,
                all_is_null,
                choices,
                ..
            } => {
                out = out
                    .child(self.variable(parameter, window, cx))
                    .child(self.value_type(&id, *value_type, cx))
                    .child(self.filter_check(
                        &id,
                        "multi",
                        localization::text("kusto_studio.dashboards.edit.multi_check"),
                        *multi,
                        cx,
                        |p, checked| {
                            if let ParamKind::Select { multi, .. } = &mut p.kind {
                                *multi = checked;
                            }
                        },
                    ))
                    .child(self.filter_check(
                        &id,
                        "all",
                        localization::text("kusto_studio.dashboards.edit.all_check"),
                        *include_all,
                        cx,
                        |p, checked| {
                            if let ParamKind::Select { include_all, .. } = &mut p.kind {
                                *include_all = checked;
                            }
                        },
                    ));
                if *include_all && *multi {
                    out = out.child(self.filter_check(
                        &id,
                        "null",
                        localization::text("kusto_studio.dashboards.edit.all_null_check"),
                        *all_is_null,
                        cx,
                        |p, checked| {
                            if let ParamKind::Select { all_is_null, .. } = &mut p.kind {
                                *all_is_null = checked;
                            }
                        },
                    ));
                }
                out = match choices {
                    Choices::Fixed { values } => out.child(self.query(
                        "param/values",
                        localization::text("kusto_studio.dashboards.edit.values_label"),
                        &choices_text(values),
                        window,
                        cx,
                        on(|p, text| {
                            if let ParamKind::Select {
                                choices: Choices::Fixed { values },
                                ..
                            } = &mut p.kind
                            {
                                *values = parse_choices(&text);
                            }
                        }),
                    )),
                    Choices::Query {
                        query,
                        source,
                        value_column,
                        label_column,
                    } => self.values_query(
                        out,
                        &id,
                        (query.as_str(), source),
                        (value_column.as_deref(), label_column.as_deref()),
                        window,
                        cx,
                    ),
                };
            }
            ParamKind::DataSource { .. } => {
                out = out.child(dim(localization::text(
                    "kusto_studio.dashboards.edit.source_filter_hint",
                )));
            }
        }
        if !parameter.variables().is_empty() {
            out = out.child(dim(localization::text(
                "kusto_studio.dashboards.edit.variable_hint",
            )));
        }
        let pages = self.doc.pages.clone();
        if pages.len() > 1 {
            out = out.child(heading(localization::text(
                "kusto_studio.dashboards.edit.shown_on_heading",
            )));
            for (i, page) in pages.iter().enumerate() {
                let (filter, page_id) = (id.clone(), page.id.clone());
                let all: Vec<String> = pages.iter().map(|p| p.id.clone()).collect();
                out = out.child(self.check(
                    &format!("param-page-{i}"),
                    page_name(&page.name, i),
                    parameter.shown_on(&page.id),
                    cx,
                    move |doc, checked| {
                        with_filter(doc, &filter, |p| {
                            let mut on = p.pages.take().unwrap_or_else(|| all.clone());
                            on.retain(|id| *id != page_id);
                            if checked {
                                on.push(page_id.clone());
                            }
                            p.pages = (on.len() < all.len()).then_some(on);
                        });
                    },
                ));
            }
        }
        let (keep, gone) = (id.clone(), id.clone());
        out.child(
            buttons()
                .child(self.action(
                    "param-default",
                    localization::text("kusto_studio.dashboards.edit.default_button"),
                    cx,
                    move |this, cx| this.keep_as_default(&keep, cx),
                ))
                .child(self.action(
                    "param-remove",
                    localization::text("kusto_studio.dashboards.edit.remove_filter_button"),
                    cx,
                    move |this, cx| {
                        this.edit(cx, |doc| doc.remove_parameter(&gone));
                        this.values.remove(&gone);
                        this.options.remove(&gone);
                        this.lists.remove(&gone);
                        this.select(Target::Board, cx);
                        this.run_needed(cx);
                    },
                )),
        )
        .into_any_element()
    }

    fn variable(
        &mut self,
        parameter: &Parameter,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let id = parameter.id.clone();
        let name = parameter
            .variables()
            .first()
            .map(|v| (*v).to_string())
            .unwrap_or_default();
        self.text(
            "param/variable",
            variable_label(),
            &name,
            window,
            cx,
            move |doc, text| {
                with_filter(doc, &id, |p| {
                    if let ParamKind::FreeText { variable, .. }
                    | ParamKind::Select { variable, .. } = &mut p.kind
                    {
                        *variable = text.trim().to_string();
                    }
                });
            },
        )
    }

    fn value_type(&self, id: &str, current: ValueType, cx: &mut Context<Self>) -> Div {
        let options = ValueType::ALL
            .into_iter()
            .map(|wanted| {
                let id = id.to_string();
                Pick::new(
                    wanted.keyword().to_string(),
                    wanted == current,
                    move |this, cx| {
                        this.edit(cx, |doc| {
                            with_filter(doc, &id, |p| {
                                if let ParamKind::FreeText { value_type, .. }
                                | ParamKind::Select { value_type, .. } = &mut p.kind
                                {
                                    *value_type = wanted;
                                }
                            });
                        });
                        this.run_needed(cx);
                    },
                )
            })
            .collect();
        self.pick(
            "param-type",
            localization::text("kusto_studio.dashboards.edit.type_label"),
            options,
            cx,
        )
    }

    fn filter_check(
        &self,
        id: &str,
        part: &str,
        label: String,
        checked: bool,
        cx: &mut Context<Self>,
        set: fn(&mut Parameter, bool),
    ) -> Checkbox {
        let id = id.to_string();
        self.check(
            &format!("param-{part}"),
            label,
            checked,
            cx,
            move |doc, checked| with_filter(doc, &id, |p| set(p, checked)),
        )
    }

    fn values_query(
        &mut self,
        out: Div,
        id: &str,
        (query, source): (&str, &SourceRef),
        (value, label): (Option<&str>, Option<&str>),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let on = |change: fn(&mut Choices, String)| {
            let id = id.to_string();
            move |doc: &mut Dashboard, text: String| {
                with_filter(doc, &id, |p| {
                    if let ParamKind::Select { choices, .. } = &mut p.kind {
                        change(choices, text);
                    }
                });
            }
        };
        let out = out.child(self.query(
            "param/query",
            localization::text("kusto_studio.dashboards.edit.values_query_label"),
            query,
            window,
            cx,
            on(|c, text| {
                if let Choices::Query { query, .. } = c {
                    *query = text;
                }
            }),
        ));
        let (filter, load) = (id.to_string(), id.to_string());
        let out = out.children(
            self.sources("param-source", source, cx, move |doc, chosen| {
                with_filter(doc, &filter, |p| {
                    if let ParamKind::Select {
                        choices: Choices::Query { source, .. },
                        ..
                    } = &mut p.kind
                    {
                        *source = chosen;
                    }
                });
            }),
        );
        out.child(self.text(
            "param/value-column",
            localization::text("kusto_studio.dashboards.edit.value_column_label"),
            value.unwrap_or_default(),
            window,
            cx,
            on(|c, text| {
                if let Choices::Query { value_column, .. } = c {
                    *value_column = blank_is_none(text);
                }
            }),
        ))
        .child(self.text(
            "param/label-column",
            localization::text("kusto_studio.dashboards.edit.label_column_label"),
            label.unwrap_or_default(),
            window,
            cx,
            on(|c, text| {
                if let Choices::Query { label_column, .. } = c {
                    *label_column = blank_is_none(text);
                }
            }),
        ))
        .child(buttons().child(self.action(
            "param-load",
            load_values_label(),
            cx,
            move |this, cx| {
                this.load_lists(Lists::One(&load), cx);
                cx.notify();
            },
        )))
    }

    /// Open the dashboard with the filter as it is set now.
    fn keep_as_default(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(value) = self.value(id) else {
            return;
        };
        self.edit(cx, |doc| {
            with_filter(doc, id, |p| match (&mut p.kind, value) {
                (ParamKind::TimeRange { default, .. }, ParamValue::Range(range)) => {
                    *default = range;
                }
                (ParamKind::FreeText { default, .. }, ParamValue::Text(text)) => *default = text,
                (ParamKind::Select { default, .. }, ParamValue::Selection(chosen)) => {
                    *default = chosen;
                }
                (ParamKind::DataSource { default }, ParamValue::Source(source)) => {
                    *default = source;
                }
                _ => {}
            });
        });
        self.values.remove(id);
    }

    // ---- Data sources and base queries --------------------------------

    fn source_editor(
        &mut self,
        source: &DataSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = source.id.clone();
        let on = |change: fn(&mut DataSource, String)| {
            let id = id.clone();
            move |doc: &mut Dashboard, text: String| {
                if let Some(source) = doc.sources.iter_mut().find(|s| s.id == id) {
                    change(source, text);
                }
            }
        };
        let used = self
            .doc
            .tiles
            .iter()
            .any(|t| t.source == SourceRef::Source { id: id.clone() });
        let out = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .child(self.text(
                "source/name",
                localization::text("kusto_studio.dashboards.edit.source_name_label"),
                &source.name,
                window,
                cx,
                on(|s, text| s.name = text),
            ))
            .child(self.text(
                "source/cluster",
                localization::text("kusto_studio.dashboards.edit.cluster_label"),
                source.cluster.as_deref().unwrap_or_default(),
                window,
                cx,
                on(|s, text| s.cluster = blank_is_none(text)),
            ))
            .child(self.text(
                "source/database",
                localization::text("kusto_studio.dashboards.edit.database_label"),
                source.database.as_deref().unwrap_or_default(),
                window,
                cx,
                on(|s, text| s.database = blank_is_none(text)),
            ))
            .child(dim(localization::text(
                "kusto_studio.dashboards.edit.cluster_hint",
            )));
        if used {
            return out
                .child(dim(localization::text(
                    "kusto_studio.dashboards.edit.source_in_use",
                )))
                .into_any_element();
        }
        out.child(buttons().child(self.action(
            "source-remove",
            localization::text("kusto_studio.dashboards.edit.remove_source_button"),
            cx,
            move |this, cx| {
                this.edit(cx, |doc| doc.sources.retain(|s| s.id != id));
                this.select(Target::Board, cx);
                this.run_needed(cx);
            },
        )))
        .into_any_element()
    }

    fn base_editor(
        &mut self,
        base: &BaseQuery,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = base.id.clone();
        let on = |change: fn(&mut BaseQuery, String)| {
            let id = id.clone();
            move |doc: &mut Dashboard, text: String| {
                if let Some(base) = doc.base_queries.iter_mut().find(|b| b.id == id) {
                    change(base, text);
                }
            }
        };
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .child(self.text(
                "base/variable",
                variable_label(),
                &base.variable,
                window,
                cx,
                on(|b, text| b.variable = text.trim().to_string()),
            ))
            .child(self.query(
                "base/query",
                localization::text("kusto_studio.dashboards.edit.query_label"),
                &base.query,
                window,
                cx,
                on(|b, text| b.query = text),
            ))
            .child(dim(localization::text(
                "kusto_studio.dashboards.edit.base_hint",
            )))
            .child(buttons().child(self.action(
                "base-remove",
                localization::text("kusto_studio.dashboards.edit.remove_base_button"),
                cx,
                move |this, cx| {
                    this.edit(cx, |doc| doc.base_queries.retain(|b| b.id != id));
                    this.select(Target::Board, cx);
                    this.run_needed(cx);
                },
            )))
            .into_any_element()
    }

    /// The tile's query as it is sent, filters filled in.
    fn open_query(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(tile) = self.doc.tile(id) else {
            return;
        };
        match self.plan(&tile.text, &tile.source) {
            Ok(plan) => self.ctx.open_kql(tile_name(tile), plan.text, cx),
            Err(failure) => {
                self.notice = Some(super::view::failure_text(&failure));
                cx.notify();
            }
        }
    }
}

fn select_kind(board: &Board, choices: Choices) -> ParamKind {
    ParamKind::Select {
        variable: free_variable(&board.doc, "_value"),
        value_type: ValueType::String,
        multi: true,
        include_all: true,
        all_is_null: true,
        choices,
        default: Selection::All,
    }
}

fn set_value(condition: &mut Condition, at: usize, text: String) {
    while condition.values.len() <= at {
        condition.values.push(String::new());
    }
    condition.values[at] = text.trim().to_string();
}

fn description_label() -> String {
    localization::text("kusto_studio.dashboards.edit.description_label")
}

fn title_label() -> String {
    localization::text("kusto_studio.dashboards.edit.title_label")
}

fn variable_label() -> String {
    localization::text("kusto_studio.dashboards.edit.variable_label")
}
/// The button that loads the values of a filter, here and in the filter bar.
pub(super) fn load_values_label() -> String {
    localization::text("kusto_studio.dashboards.edit.load_values_button")
}
