//! Model refreshes, statistics and Direct Lake checks.

// The browser build has only the sample tenant, so what a live tenant fills
// in is never built there.
#![cfg_attr(target_arch = "wasm32", allow(dead_code))]

mod checks;
mod direct_lake;
mod refreshes;
mod statistics;

use std::collections::HashMap;

use sqlly_core::{CellValue, ResultColumn};
use sqlly_datatable::SqllyDataTable;
use sqlly_fabric::bpa::BpaReport;
use sqlly_fabric::models::refreshes::{RefreshLimit, refresh_limit};
use sqlly_fabric::models::sample as sample_models;
use sqlly_fabric::workspace_meta::Capacity;

use super::super::*;
use super::PanelQueryResult;
use crate::dialog::DialogFrame;

pub(super) const ICON: AppIcon = AppIcon::View;

const DIALOG_WIDTH: f32 = 480.0;

type Grid = Entity<SqllyDataTable>;
/// What a grid was built from: the model or file, when it was read, and the
/// app language.
type GridSignature = (u64, String, DateTime<Utc>, u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tab {
    Refreshes,
    Capacity,
    Checks,
    Statistics,
    DirectLake,
}

pub(in crate::fabric_studio) struct PanelState {
    tab: Tab,
    refreshes: HashMap<ResourceKey, Load<refreshes::HistoryView>>,
    history_grid: grid_cache::GridCache<GridSignature, Grid>,
    /// Every capacity the account sees; tells a model's limits.
    capacities: Load<Vec<Capacity>>,
    /// Refresh totals by capacity ID.
    capacity_refreshes: HashMap<String, Load<refreshes::CapacityView>>,
    capacity_grid: grid_cache::GridCache<GridSignature, Grid>,
    /// The refresh or cancel the open dialog asks about.
    pending: Option<refreshes::Pending>,
    /// A start or cancel is on its way to the service.
    sending: bool,
    outcome: Option<(ResourceKey, refreshes::Outcome)>,
    dialog_frame: DialogFrame,
    dialog_focus: FocusHandle,
    /// The last checked definition and its findings.
    checked: Option<(Arc<DecodedDefinition>, Rc<BpaReport>)>,
    checks_list: entry_list::EntryList<usize, (ResourceKey, u64)>,
    statistics: statistics::Statistics,
    traits: HashMap<ResourceKey, Load<direct_lake::TraitsView>>,
    direct_lake_grid: grid_cache::GridCache<direct_lake::TableRows, Grid>,
}

impl PanelState {
    pub(super) fn new(_window: &mut Window, cx: &mut Context<FabricStudioView>) -> Self {
        Self {
            tab: Tab::Refreshes,
            refreshes: HashMap::new(),
            history_grid: Default::default(),
            capacities: Load::NotLoaded,
            capacity_refreshes: HashMap::new(),
            capacity_grid: Default::default(),
            pending: None,
            sending: false,
            outcome: None,
            dialog_frame: DialogFrame::new_auto(Theme::scaled(DIALOG_WIDTH)),
            dialog_focus: cx.focus_handle(),
            checked: None,
            checks_list: Default::default(),
            statistics: Default::default(),
            traits: HashMap::new(),
            direct_lake_grid: Default::default(),
        }
    }

    /// Drops everything loaded for the previous account or sample.
    pub(super) fn reset(&mut self) {
        self.refreshes.clear();
        self.capacities = Load::NotLoaded;
        self.capacity_refreshes.clear();
        self.pending = None;
        self.sending = false;
        self.outcome = None;
        self.checked = None;
        self.statistics = Default::default();
        self.traits.clear();
    }
}

fn text_column(key: &str) -> ResultColumn {
    ResultColumn {
        name: t(key),
        data_type: "nvarchar".into(),
        nullable: true,
    }
}

fn number_column(key: &str) -> ResultColumn {
    ResultColumn {
        name: t(key),
        data_type: "bigint".into(),
        nullable: true,
    }
}

/// A count the service or file gave; an unknown one is NULL, never 0.
fn number_cell(v: Option<u64>) -> CellValue {
    v.map_or(CellValue::Null, |v| {
        CellValue::I64(i64::try_from(v).unwrap_or(i64::MAX))
    })
}

fn text_cell(v: Option<String>) -> CellValue {
    v.map_or(CellValue::Null, CellValue::String)
}

fn time_cell(v: Option<DateTime<Utc>>) -> CellValue {
    text_cell(v.map(|at| at.format("%Y-%m-%d %H:%M:%S").to_string()))
}

fn dim_line(text: String) -> Div {
    div()
        .min_w_0()
        .whitespace_normal()
        .text_color(Theme::text_dim())
        .child(text)
}

fn warning_line(text: String) -> Div {
    div()
        .flex()
        .flex_row()
        .items_start()
        .gap(s(6.0))
        .min_w_0()
        .child(glyph(IconName::TriangleAlert, Theme::warning()))
        .child(div().flex_1().min_w_0().whitespace_normal().child(text))
}

/// The block above a grid: actions and lines about what is shown.
fn tab_top() -> Div {
    div()
        .flex_none()
        .flex()
        .flex_col()
        .gap(s(6.0))
        .px(s(16.0))
        .py(s(10.0))
        .border_b_1()
        .border_color(Theme::border())
}

fn button_row() -> Div {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(s(8.0))
}

/// A tab with `top` above and `rest` filling what is left.
fn tab_page(top: Div, rest: AnyElement) -> AnyElement {
    div()
        .size_full()
        .flex()
        .flex_col()
        .child(top)
        .child(div().flex_1().min_h_0().child(rest))
        .into_any_element()
}

impl FabricStudioView {
    pub(super) fn render_models(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if matches!(self.state.mode, Mode::Idle) {
            return self.render_not_loaded(cx);
        }
        let item = self.state.selected_item().cloned();
        let tab = self.panels.models.tab;
        let header = self
            .section_header(Section::Models, cx)
            .when_some(item.as_ref(), |d, item| d.child(self.item_scope(item)))
            .child(self.render_models_tabs(tab, cx));
        let model = item.filter(|item| item.item_type == ItemType::SemanticModel);
        let body = match (tab, model) {
            // A statistics file needs no model.
            (Tab::Statistics, _) => self.render_model_statistics(cx),
            (_, None) => self.render_center_state(
                ICON,
                t("fabric_studio.models.pick_title"),
                t("fabric_studio.models.pick_body"),
                Some(
                    Button::new("fabric-models-pick")
                        .small()
                        .label(t("fabric_studio.models.pick_button"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.select_section(Section::Inventory, cx);
                        })),
                ),
            ),
            (Tab::Refreshes, Some(model)) => self.render_model_refreshes(&model, cx),
            (Tab::Capacity, Some(model)) => self.render_model_capacity_refreshes(&model, cx),
            (Tab::Checks, Some(model)) => self.render_model_checks(&model, cx),
            (Tab::DirectLake, Some(model)) => self.render_model_direct_lake(&model, cx),
        };
        let dialog = self.render_model_dialog(window, cx);
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(div().flex_1().min_h_0().child(body))
            .children(dialog)
            .into_any_element()
    }

    fn render_models_tabs(&self, tab: Tab, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let view = cx.entity();
        segmented_control(
            "fabric-models-tab",
            [
                (Tab::Refreshes, t("fabric_studio.models.tab_refreshes")),
                (Tab::Capacity, t("fabric_studio.models.tab_capacity")),
                (Tab::Checks, t("fabric_studio.models.tab_checks")),
                (Tab::Statistics, t("fabric_studio.models.tab_statistics")),
                (Tab::DirectLake, t("fabric_studio.models.tab_direct_lake")),
            ],
            tab,
            move |tab, _window, app| {
                view.update(app, |this, cx| {
                    this.panels.models.tab = tab;
                    this.notice = None;
                    cx.notify();
                });
            },
        )
    }

    pub(super) fn reload_models(&mut self, cx: &mut Context<Self>) {
        let Some(key) = self.state.selected.clone() else {
            return;
        };
        match self.panels.models.tab {
            Tab::Refreshes => self.load_model_refreshes(key, cx),
            Tab::Capacity => self.load_model_capacity_refreshes(cx),
            Tab::Checks => self.load_definition_if_needed(cx),
            Tab::Statistics => {}
            Tab::DirectLake => self.load_model_direct_lake(cx),
        }
    }

    pub(super) fn apply_models_query(
        &mut self,
        _request: u64,
        _result: PanelQueryResult,
        _cx: &mut Context<Self>,
    ) {
        // This section runs no SQL.
    }

    /// The capacities, read once per load. They only decide which limits
    /// apply, so a failure leaves the limits unknown instead of stopping
    /// the section.
    fn load_model_capacities(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.panels.models.capacities, Load::NotLoaded) {
            return;
        }
        if self.state.is_sample() {
            self.panels.models.capacities = Load::Ready(sample_models::sample_capacities());
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.panels.models.capacities = Load::Loading;
            self.with_token(
                Op::Panel(Section::Models),
                cx,
                async move |live, _progress| live.client().list_capacities().await,
                move |this, result, _cx| {
                    this.panels.models.capacities = match result {
                        Ok(Ok(listing)) => Load::Ready(listing.items),
                        Ok(Err(e)) => Load::Failed(Failure::Api(e)),
                        Err(f) => Load::Failed(f),
                    };
                },
            );
        }
        #[cfg(target_arch = "wasm32")]
        let _ = cx;
    }

    /// The capacities this section loaded; empty before that.
    pub(in crate::fabric_studio) fn model_capacities(&self) -> &[Capacity] {
        self.panels
            .models
            .capacities
            .ready()
            .map_or(&[], Vec::as_slice)
    }

    fn model_capacity_id(&self, key: &ResourceKey) -> Option<String> {
        self.state
            .inventory
            .ready()?
            .workspace(&key.workspace_id)?
            .capacity_id
            .clone()
            .filter(|id| !id.is_empty())
    }

    fn model_refresh_limit(&self, key: &ResourceKey) -> RefreshLimit {
        let capacities = self.panels.models.capacities.ready();
        refresh_limit(
            self.model_capacity_id(key).as_deref(),
            capacities.map_or(&[], Vec::as_slice),
        )
    }

    /// The model's definition, or what to show while there is none.
    /// `start` is the button that reads it.
    fn model_definition(
        &self,
        key: &ResourceKey,
        title: String,
        body: String,
        start: Button,
        cx: &mut Context<Self>,
    ) -> Result<Arc<DecodedDefinition>, AnyElement> {
        match self.state.definitions.get(key) {
            Some(Load::Ready(def)) => Ok(def.clone()),
            Some(Load::Loading) => Err(self.render_center_state(
                AppIcon::Loading,
                t("fabric_studio.definition.loading_title"),
                t("fabric_studio.definition.loading_body"),
                None,
            )),
            Some(Load::Failed(f)) => {
                Err(self.render_failure(f, RetryTarget::Definition(key.clone()), cx))
            }
            Some(Load::NotLoaded) | None => {
                Err(self.render_center_state(ICON, title, body, Some(start)))
            }
        }
    }
}
