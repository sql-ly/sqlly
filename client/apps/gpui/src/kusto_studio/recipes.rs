//! Recipes: pick a question, a table and a few columns, and get ready KQL for
//! operators such as anomaly detection, clustering and funnels. Nothing runs
//! here: the KQL opens in a query tab.

use std::collections::{BTreeMap, HashMap};

use gpui::prelude::*;
use gpui::{AnyElement, AnyView, App, Context, Entity, Render, Subscription, Window, div, px};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::select::{SearchableVec, Select, SelectEvent, SelectState};
use gpui_component::{Disableable as _, Sizable as _};
use sqlly_kusto::RawTable;
use sqlly_kusto::recipes::{Category, Field, Input as FieldInput, Need, Problem, Recipe, Values};
use sqlly_kusto::text::entity;

use super::StudioContext;
use super::kit::{self, CancelOnDrop, Load};
use crate::chosen_button::ChosenButton as _;
use crate::localization;
use crate::theme::Theme;

type Picker = Entity<SelectState<SearchableVec<String>>>;

struct Column {
    name: String,
    kind: String,
}

pub fn build(ctx: StudioContext, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| RecipesView::new(ctx, window, cx)).into()
}

struct RecipesView {
    ctx: StudioContext,
    search: Entity<InputState>,
    query: String,
    open: Option<Recipe>,
    values: Values,
    inputs: HashMap<Field, Entity<InputState>>,
    pickers: HashMap<Field, Picker>,
    form_events: Vec<Subscription>,
    /// The pickers hold an older list than `tables` and `columns` do.
    pickers_stale: bool,
    tables: Load<Vec<String>>,
    tables_cut: bool,
    /// By the field that names the table.
    columns: HashMap<Field, Load<Vec<Column>>>,
    /// Name in lower case, and whether it is on. `None` until the cluster
    /// answers, and when it does not.
    plugins: Option<BTreeMap<String, bool>>,
    loading_tables: Option<CancelOnDrop>,
    loading_views: Option<CancelOnDrop>,
    loading_plugins: Option<CancelOnDrop>,
    loading_columns: HashMap<Field, CancelOnDrop>,
    _search_events: Subscription,
}

fn names(table: &RawTable, column: &[&str]) -> Vec<String> {
    (0..table.rows.len())
        .filter_map(|row| table.text(row, column))
        .filter(|name| !name.is_empty())
        .collect()
}

fn read_columns(table: &RawTable) -> Vec<Column> {
    (0..table.rows.len())
        .filter_map(|row| {
            Some(Column {
                name: table.text(row, &["ColumnName"])?,
                kind: table
                    .text(row, &["ColumnType", "DataType"])
                    .unwrap_or_default(),
            })
        })
        .collect()
}

fn read_plugins(table: &RawTable) -> BTreeMap<String, bool> {
    (0..table.rows.len())
        .filter_map(|row| {
            Some((
                table.text(row, &["PluginName"])?.to_lowercase(),
                table.boolean(row, &["IsEnabled"])?,
            ))
        })
        .collect()
}

/// Whether every word typed is in the recipe's words or operator names.
fn matches(recipe: Recipe, query: &str) -> bool {
    let words = format!(
        "{} {} {}",
        localization::text(title_key(recipe)),
        localization::text(when_key(recipe)),
        recipe.operators().join(" ")
    )
    .to_lowercase();
    query
        .to_lowercase()
        .split_whitespace()
        .all(|word| words.contains(word))
}

impl RecipesView {
    fn new(ctx: StudioContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| {
            InputState::new(window, cx).placeholder(localization::input_placeholder(
                window,
                cx,
                "kusto_studio.recipes.search_placeholder",
            ))
        });
        let events = cx.subscribe(&search, |this: &mut Self, state, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.query = state.read(cx).value().to_string();
                cx.notify();
            }
        });
        let mut view = Self {
            ctx,
            search,
            query: String::new(),
            open: None,
            values: Values::default(),
            inputs: HashMap::new(),
            pickers: HashMap::new(),
            form_events: Vec::new(),
            pickers_stale: false,
            tables: Load::Idle,
            tables_cut: false,
            columns: HashMap::new(),
            plugins: None,
            loading_tables: None,
            loading_views: None,
            loading_plugins: None,
            loading_columns: HashMap::new(),
            _search_events: events,
        };
        view.load_tables(cx);
        let ctx = view.ctx.clone();
        view.loading_plugins = Some(kit::run_read(
            &ctx,
            ".show plugins",
            cx,
            |this: &mut Self, result, _| {
                this.plugins = result.ok().map(|table| read_plugins(&table));
            },
        ));
        view
    }

    fn load_tables(&mut self, cx: &mut Context<Self>) {
        self.tables = Load::Loading;
        let ctx = self.ctx.clone();
        self.loading_views = None;
        self.loading_tables = Some(kit::run_read(
            &ctx,
            ".show tables | project TableName | sort by TableName asc",
            cx,
            |this: &mut Self, result, cx| {
                match result {
                    Ok(table) => {
                        this.tables_cut = table.truncated;
                        this.tables = Load::Ready(names(&table, &["TableName"]));
                        this.load_views(cx);
                    }
                    Err(error) => this.tables = Load::Error(error),
                }
                this.pickers_stale = true;
            },
        ));
    }

    /// Materialized views are queried like tables. Without them the tables
    /// are still worth offering, so a failure here is not shown.
    fn load_views(&mut self, cx: &mut Context<Self>) {
        let ctx = self.ctx.clone();
        self.loading_views = Some(kit::run_read(
            &ctx,
            ".show materialized-views | project Name | sort by Name asc",
            cx,
            |this: &mut Self, result, _| {
                let Ok(views) = result else {
                    return;
                };
                if let Load::Ready(tables) = &mut this.tables {
                    tables.extend(names(&views, &["Name"]));
                    this.pickers_stale = true;
                }
            },
        ));
    }

    fn load_columns(&mut self, field: Field, cx: &mut Context<Self>) {
        let Some(table) = self.values.first(field).map(entity) else {
            return;
        };
        self.columns.insert(field, Load::Loading);
        self.pickers_stale = true;
        let ctx = self.ctx.clone();
        let running = kit::run_read(
            &ctx,
            format!("{table} | getschema | project ColumnName, ColumnType"),
            cx,
            move |this: &mut Self, result, _| {
                let load = match result {
                    Ok(table) => Load::Ready(read_columns(&table)),
                    Err(error) => Load::Error(error),
                };
                this.columns.insert(field, load);
                this.pickers_stale = true;
            },
        );
        self.loading_columns.insert(field, running);
    }

    fn choose_table(&mut self, field: Field, table: Option<String>, cx: &mut Context<Self>) {
        self.values.set(field, table.unwrap_or_default());
        self.columns.remove(&field);
        self.loading_columns.remove(&field);
        // A column of the old table means nothing in the new one.
        for recipe in Recipe::ALL {
            for own in recipe.fields() {
                if let FieldInput::Column(of, _) | FieldInput::ManyColumns(of, _) = own.input()
                    && of == field
                {
                    self.values.clear(*own);
                }
            }
        }
        self.pickers_stale = true;
        self.load_columns(field, cx);
        cx.notify();
    }

    fn open_recipe(&mut self, recipe: Recipe, window: &mut Window, cx: &mut Context<Self>) {
        self.open = Some(recipe);
        self.inputs.clear();
        self.pickers.clear();
        self.form_events.clear();
        for field in recipe.fields().iter().copied() {
            match field.input() {
                FieldInput::Table | FieldInput::Column(..) => {
                    let picker = cx.new(|cx| {
                        SelectState::new(SearchableVec::new(Vec::<String>::new()), None, window, cx)
                            .searchable(true)
                    });
                    self.form_events.push(cx.subscribe(
                        &picker,
                        move |this: &mut Self,
                              _,
                              event: &SelectEvent<SearchableVec<String>>,
                              cx| {
                            let SelectEvent::Confirm(value) = event;
                            if field.input() == FieldInput::Table {
                                this.choose_table(field, value.clone(), cx);
                            } else {
                                this.values.set(field, value.clone().unwrap_or_default());
                                cx.notify();
                            }
                        },
                    ));
                    self.pickers.insert(field, picker);
                }
                FieldInput::ManyColumns(..) => {}
                FieldInput::Text | FieldInput::List | FieldInput::Span | FieldInput::Count(_) => {
                    let value = self.values.first(field).unwrap_or_default().to_string();
                    let input = cx.new(|cx| {
                        InputState::new(window, cx)
                            .placeholder(field.default_value().unwrap_or_default())
                    });
                    input.update(cx, |state, cx| state.set_value(value, window, cx));
                    self.form_events.push(cx.subscribe(
                        &input,
                        move |this: &mut Self, state, event: &InputEvent, cx| {
                            if matches!(event, InputEvent::Change) {
                                this.values.set(field, state.read(cx).value().to_string());
                                cx.notify();
                            }
                        },
                    ));
                    self.inputs.insert(field, input);
                }
            }
        }
        self.pickers_stale = true;
        cx.notify();
    }

    fn suitable(&self, field: Field) -> Vec<String> {
        match field.input() {
            FieldInput::Table => self.tables.ready().cloned().unwrap_or_default(),
            FieldInput::Column(of, kind) | FieldInput::ManyColumns(of, kind) => self
                .columns
                .get(&of)
                .and_then(Load::ready)
                .into_iter()
                .flatten()
                .filter(|column| kind.suit(&column.kind))
                .map(|column| column.name.clone())
                .collect(),
            _ => Vec::new(),
        }
    }

    fn sync_pickers(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !std::mem::take(&mut self.pickers_stale) {
            return;
        }
        for (field, picker) in &self.pickers {
            let items = self.suitable(*field);
            let chosen = self.values.first(*field).map(str::to_string);
            picker.update(cx, |state, cx| {
                state.set_items(SearchableVec::new(items), window, cx);
                match chosen {
                    Some(chosen) => state.set_selected_value(&chosen, window, cx),
                    None => state.set_selected_index(None, window, cx),
                }
            });
        }
    }

    fn gallery(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let mut body = div().flex().flex_col().gap(px(s(12.0))).child(
            div()
                .max_w(px(s(420.0)))
                .child(Input::new(&self.search).small().cleanable(true)),
        );
        let mut found = false;
        for category in [
            Category::TimeSeries,
            Category::Patterns,
            Category::Vectors,
            Category::Network,
            Category::Behavior,
        ] {
            let recipes: Vec<Recipe> = Recipe::ALL
                .into_iter()
                .filter(|recipe| recipe.category() == category && matches(*recipe, &self.query))
                .collect();
            if recipes.is_empty() {
                continue;
            }
            found = true;
            let mut rows = div().flex().flex_col().gap(px(s(6.0)));
            for recipe in recipes {
                rows = rows.child(
                    div()
                        .id(recipe.id())
                        .debug_selector(move || format!("kusto-recipe-{}", recipe.id()))
                        .p(px(s(10.0)))
                        .rounded(px(s(6.0)))
                        .border_1()
                        .border_color(Theme::border())
                        .cursor_pointer()
                        .hover(|style| style.border_color(Theme::text_dim()))
                        .flex()
                        .flex_col()
                        .gap(px(s(2.0)))
                        .child(
                            div()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(localization::text(title_key(recipe))),
                        )
                        .child(
                            div()
                                .text_color(Theme::text_dim())
                                .child(localization::text(when_key(recipe))),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_recipe(recipe, window, cx);
                        })),
                );
            }
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(s(6.0)))
                    .child(
                        div()
                            .text_color(Theme::text_dim())
                            .child(localization::text(category_key(category))),
                    )
                    .child(rows),
            );
        }
        if !found {
            body = body.child(
                div()
                    .text_color(Theme::text_dim())
                    .child(localization::text("kusto_studio.recipes.no_match")),
            );
        }
        body.into_any_element()
    }

    fn field(&self, field: Field, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let control = match field.input() {
            FieldInput::Table | FieldInput::Column(..) => self.pickers.get(&field).map(|picker| {
                let hint = if field.input() == FieldInput::Table {
                    localization::text("kusto_studio.recipes.table_placeholder")
                } else {
                    localization::text("kusto_studio.recipes.column_placeholder")
                };
                let loading = field.input() == FieldInput::Table
                    && matches!(self.tables, Load::Idle | Load::Loading);
                Select::new(picker)
                    .small()
                    .disabled(loading)
                    .placeholder(hint)
                    .cleanable(field.optional())
                    .into_any_element()
            }),
            FieldInput::ManyColumns(..) => {
                let chosen = self.values.all(field);
                let columns = self.suitable(field);
                (!columns.is_empty()).then(|| {
                    div()
                        .id("kusto-recipe-columns")
                        .max_h(px(s(160.0)))
                        .overflow_y_scroll()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(s(4.0)))
                        .children(columns.into_iter().enumerate().map(|(at, name)| {
                            Button::new(("kusto-recipe-column", at))
                                .xsmall()
                                .chosen(chosen.contains(&name))
                                .label(name.clone())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.values.toggle(field, &name);
                                    cx.notify();
                                }))
                        }))
                        .into_any_element()
                })
            }
            _ => self
                .inputs
                .get(&field)
                .map(|input| Input::new(input).small().into_any_element()),
        };
        let waiting = match field.input() {
            FieldInput::Table => match &self.tables {
                Load::Loading => Some(kit::loading()),
                Load::Error(error) => Some(kit::error_block(error)),
                _ => None,
            },
            // One message for each table, beside the table it is about.
            _ => None,
        };
        let of_table = (field.input() == FieldInput::Table)
            .then(|| self.columns.get(&field))
            .flatten()
            .and_then(|columns| match columns {
                Load::Loading => Some(kit::loading()),
                Load::Error(error) => Some(kit::error_block(error)),
                _ => None,
            });
        div()
            .flex()
            .flex_col()
            .gap(px(s(3.0)))
            .child(localization::text(field_key(field)))
            .children(control)
            .children(waiting)
            .children(of_table)
            .into_any_element()
    }

    /// What the cluster must allow, and what it said about it.
    fn need(&self, need: Need, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let explained = match need {
            Need::Plugin(_) => None,
            Need::Python => Some(localization::text("kusto_studio.recipes.need_python")),
            Need::Model => Some(localization::text("kusto_studio.recipes.need_model")),
            Need::TableAdmin => Some(localization::text("kusto_studio.recipes.need_table_admin")),
        };
        let mut block = div().flex().flex_col().items_start().gap(px(s(4.0)));
        if let Some(explained) = explained {
            block = block.child(div().text_color(Theme::warning()).child(explained));
        }
        let Some(plugin) = need.plugin() else {
            return block.into_any_element();
        };
        let known = self
            .plugins
            .as_ref()
            .and_then(|plugins| plugins.get(plugin).copied());
        let (state, color) = match known {
            Some(true) => (
                localization::format("kusto_studio.recipes.plugin_on", &[("plugin", plugin)]),
                Theme::text_dim(),
            ),
            Some(false) => (
                localization::format("kusto_studio.recipes.plugin_off", &[("plugin", plugin)]),
                Theme::warning(),
            ),
            None => (
                localization::format("kusto_studio.recipes.plugin_unknown", &[("plugin", plugin)]),
                Theme::text_dim(),
            ),
        };
        block = block.child(div().text_color(color).child(state));
        // Python is added to the cluster in the Azure portal, not by command.
        if known == Some(false) && need != Need::Python {
            block = block.child(
                Button::new("kusto-recipe-enable")
                    .xsmall()
                    .outline()
                    .label(localization::text("kusto_studio.recipes.enable_button"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let ctx = this.ctx.clone();
                        ctx.open_kql(
                            localization::text("kusto_studio.recipes.enable_tab"),
                            enable_command(plugin),
                            cx,
                        );
                    })),
            );
        }
        block.into_any_element()
    }

    fn form(&self, recipe: Recipe, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let built = recipe.build(&self.values);
        let ready = built.is_ok();
        let preview = match &built {
            Ok(kql) => div()
                .id("kusto-recipe-preview")
                .max_h(px(s(320.0)))
                .overflow_scroll()
                .p(px(s(10.0)))
                .rounded(px(s(6.0)))
                .border_1()
                .border_color(Theme::border())
                .font_family(Theme::editor_font_family())
                // One element for each line: the text shaper takes one line.
                .children(kql.lines().map(|line| {
                    div()
                        .whitespace_nowrap()
                        .child(if line.is_empty() { " " } else { line }.to_string())
                }))
                .into_any_element(),
            Err(problem) => div()
                .text_color(Theme::text_dim())
                .child(problem_text(problem))
                .into_any_element(),
        };
        let mut form = div()
            .flex()
            .flex_col()
            .items_stretch()
            .gap(px(s(12.0)))
            .child(
                div().flex().child(
                    Button::new("kusto-recipe-back")
                        .xsmall()
                        .outline()
                        .label(localization::text("kusto_studio.recipes.back_button"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.open = None;
                            cx.notify();
                        })),
                ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(s(4.0)))
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(localization::text(title_key(recipe))),
                    )
                    .child(localization::text(when_key(recipe)))
                    .child(
                        div()
                            .text_color(Theme::text_dim())
                            .child(localization::text(limits_key(recipe))),
                    )
                    .child(
                        div()
                            .text_color(Theme::text_dim())
                            .child(localization::format(
                                "kusto_studio.recipes.operators_used",
                                &[("operators", &recipe.operators().join(", "))],
                            )),
                    ),
            );
        if let Some(need) = recipe.need() {
            form = form.child(self.need(need, cx));
        }
        if self.tables_cut {
            form = form.child(
                div()
                    .text_color(Theme::warning())
                    .child(localization::format(
                        "kusto_studio.recipes.tables_cut",
                        &[("count", &localization::count(kit::ROW_CAP))],
                    )),
            );
        }
        let mut fields = div().max_w(px(s(520.0))).flex().flex_col().gap(px(s(8.0)));
        for field in recipe.fields().iter().copied() {
            fields = fields.child(self.field(field, cx));
        }
        form.child(fields)
            .child(preview)
            .child(
                div().flex().child(
                    Button::new("kusto-recipe-open")
                        .small()
                        .primary()
                        .disabled(!ready)
                        .label(localization::text("kusto_studio.recipes.open_button"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Ok(kql) = recipe.build(&this.values) {
                                let ctx = this.ctx.clone();
                                ctx.open_kql(localization::text(title_key(recipe)), kql, cx);
                            }
                        })),
                ),
            )
            .into_any_element()
    }
}

impl Render for RecipesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_pickers(window, cx);
        let body = match self.open {
            Some(recipe) => self.form(recipe, cx),
            None => self.gallery(cx),
        };
        kit::page(
            "kusto-studio-recipes",
            localization::text("kusto_studio.recipes.title"),
            localization::text("kusto_studio.recipes.summary"),
        )
        .child(body)
    }
}

fn enable_command(plugin: &str) -> String {
    format!(".enable plugin {plugin}")
}

fn problem_text(problem: &Problem) -> String {
    let field = problem.field();
    let label = localization::text(field_key(field));
    match problem {
        Problem::Missing(_) => localization::format(
            "kusto_studio.recipes.problem_missing",
            &[("field", label.as_str())],
        ),
        Problem::Invalid(_) => match field.input() {
            FieldInput::Count(most) => {
                let most = localization::count(most as usize);
                localization::format(
                    "kusto_studio.recipes.problem_count",
                    &[("field", label.as_str()), ("most", most.as_str())],
                )
            }
            FieldInput::List => localization::format(
                "kusto_studio.recipes.problem_steps",
                &[("field", label.as_str())],
            ),
            FieldInput::Text if field == Field::QueryVector => localization::format(
                "kusto_studio.recipes.problem_vector",
                &[("field", label.as_str())],
            ),
            FieldInput::Text => localization::format(
                "kusto_studio.recipes.problem_endpoint",
                &[("field", label.as_str())],
            ),
            _ => localization::format(
                "kusto_studio.recipes.problem_span",
                &[("field", label.as_str())],
            ),
        },
    }
}

fn category_key(category: Category) -> &'static str {
    match category {
        Category::TimeSeries => "kusto_studio.recipes.category_time_series",
        Category::Patterns => "kusto_studio.recipes.category_patterns",
        Category::Vectors => "kusto_studio.recipes.category_vectors",
        Category::Network => "kusto_studio.recipes.category_network",
        Category::Behavior => "kusto_studio.recipes.category_behavior",
    }
}

fn title_key(recipe: Recipe) -> &'static str {
    match recipe {
        Recipe::Anomalies => "kusto_studio.recipes.anomalies_title",
        Recipe::Forecast => "kusto_studio.recipes.forecast_title",
        Recipe::Seasonality => "kusto_studio.recipes.seasonality_title",
        Recipe::CommonPatterns => "kusto_studio.recipes.common_patterns_title",
        Recipe::FrequentSets => "kusto_studio.recipes.frequent_sets_title",
        Recipe::CompareGroups => "kusto_studio.recipes.compare_groups_title",
        Recipe::Clusters => "kusto_studio.recipes.clusters_title",
        Recipe::SimilarVectors => "kusto_studio.recipes.similar_vectors_title",
        Recipe::Embeddings => "kusto_studio.recipes.embeddings_title",
        Recipe::VectorEncoding => "kusto_studio.recipes.vector_encoding_title",
        Recipe::IpPlaces => "kusto_studio.recipes.ip_places_title",
        Recipe::IpNetworks => "kusto_studio.recipes.ip_networks_title",
        Recipe::Sessions => "kusto_studio.recipes.sessions_title",
        Recipe::Funnel => "kusto_studio.recipes.funnel_title",
        Recipe::Retention => "kusto_studio.recipes.retention_title",
    }
}

fn when_key(recipe: Recipe) -> &'static str {
    match recipe {
        Recipe::Anomalies => "kusto_studio.recipes.anomalies_when",
        Recipe::Forecast => "kusto_studio.recipes.forecast_when",
        Recipe::Seasonality => "kusto_studio.recipes.seasonality_when",
        Recipe::CommonPatterns => "kusto_studio.recipes.common_patterns_when",
        Recipe::FrequentSets => "kusto_studio.recipes.frequent_sets_when",
        Recipe::CompareGroups => "kusto_studio.recipes.compare_groups_when",
        Recipe::Clusters => "kusto_studio.recipes.clusters_when",
        Recipe::SimilarVectors => "kusto_studio.recipes.similar_vectors_when",
        Recipe::Embeddings => "kusto_studio.recipes.embeddings_when",
        Recipe::VectorEncoding => "kusto_studio.recipes.vector_encoding_when",
        Recipe::IpPlaces => "kusto_studio.recipes.ip_places_when",
        Recipe::IpNetworks => "kusto_studio.recipes.ip_networks_when",
        Recipe::Sessions => "kusto_studio.recipes.sessions_when",
        Recipe::Funnel => "kusto_studio.recipes.funnel_when",
        Recipe::Retention => "kusto_studio.recipes.retention_when",
    }
}

fn limits_key(recipe: Recipe) -> &'static str {
    match recipe {
        Recipe::Anomalies => "kusto_studio.recipes.anomalies_limits",
        Recipe::Forecast => "kusto_studio.recipes.forecast_limits",
        Recipe::Seasonality => "kusto_studio.recipes.seasonality_limits",
        Recipe::CommonPatterns => "kusto_studio.recipes.common_patterns_limits",
        Recipe::FrequentSets => "kusto_studio.recipes.frequent_sets_limits",
        Recipe::CompareGroups => "kusto_studio.recipes.compare_groups_limits",
        Recipe::Clusters => "kusto_studio.recipes.clusters_limits",
        Recipe::SimilarVectors => "kusto_studio.recipes.similar_vectors_limits",
        Recipe::Embeddings => "kusto_studio.recipes.embeddings_limits",
        Recipe::VectorEncoding => "kusto_studio.recipes.vector_encoding_limits",
        Recipe::IpPlaces => "kusto_studio.recipes.ip_places_limits",
        Recipe::IpNetworks => "kusto_studio.recipes.ip_networks_limits",
        Recipe::Sessions => "kusto_studio.recipes.sessions_limits",
        Recipe::Funnel => "kusto_studio.recipes.funnel_limits",
        Recipe::Retention => "kusto_studio.recipes.retention_limits",
    }
}

fn field_key(field: Field) -> &'static str {
    match field {
        Field::Table => "kusto_studio.recipes.table_label",
        Field::Time => "kusto_studio.recipes.time_label",
        Field::Value => "kusto_studio.recipes.value_label",
        Field::Group => "kusto_studio.recipes.group_label",
        Field::Columns => "kusto_studio.recipes.columns_label",
        Field::NumberColumns => "kusto_studio.recipes.number_columns_label",
        Field::Split => "kusto_studio.recipes.split_label",
        Field::FirstValue => "kusto_studio.recipes.first_value_label",
        Field::SecondValue => "kusto_studio.recipes.second_value_label",
        Field::ClusterCount => "kusto_studio.recipes.cluster_count_label",
        Field::Vector => "kusto_studio.recipes.vector_label",
        Field::QueryVector => "kusto_studio.recipes.query_vector_label",
        Field::TextColumn => "kusto_studio.recipes.text_column_label",
        Field::Endpoint => "kusto_studio.recipes.endpoint_label",
        Field::Address => "kusto_studio.recipes.address_label",
        Field::NetworkTable => "kusto_studio.recipes.network_table_label",
        Field::NetworkColumn => "kusto_studio.recipes.network_column_label",
        Field::Person => "kusto_studio.recipes.person_label",
        Field::Event => "kusto_studio.recipes.event_label",
        Field::Steps => "kusto_studio.recipes.steps_label",
        Field::Lookback => "kusto_studio.recipes.lookback_label",
        Field::Bucket => "kusto_studio.recipes.bucket_label",
        Field::Points => "kusto_studio.recipes.points_label",
        Field::Gap => "kusto_studio.recipes.gap_label",
        Field::Window => "kusto_studio.recipes.window_label",
        Field::Rows => "kusto_studio.recipes.rows_label",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_recipe_is_found_by_its_operator() {
        assert!(matches(Recipe::CommonPatterns, "AutoCluster"));
        assert!(matches(Recipe::Anomalies, "series_decompose anomalies"));
        assert!(!matches(Recipe::Anomalies, "autocluster"));
        assert!(Recipe::ALL.into_iter().all(|recipe| matches(recipe, " ")));
    }

    #[test]
    fn a_plugin_the_cluster_did_not_judge_is_unknown() {
        let plugins = read_plugins(&RawTable::from_text(
            &["PluginName", "IsEnabled"],
            &[&["Basket", "true"], &["autocluster", "false"], &["r", ""]],
        ));
        assert_eq!(plugins.get("basket"), Some(&true));
        assert_eq!(plugins.get("autocluster"), Some(&false));
        assert_eq!(plugins.get("r"), None);
        assert!(read_plugins(&RawTable::from_text(&["Other"], &[&["x"]])).is_empty());
    }

    #[test]
    fn a_column_without_a_type_is_kept() {
        let columns = read_columns(&RawTable::from_text(&["ColumnName"], &[&["Id"]]));
        assert_eq!(columns.len(), 1);
        assert!(columns[0].kind.is_empty());
    }
}
