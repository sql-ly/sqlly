//! Kusto charts in the results panel: opens the chart a query's `render`
//! asked for when the run completes, switches a result between its rows and
//! its chart, and gathers what the chart is drawn from.

use sqlly_kusto::time_views::{RenderKind, RenderSpec};

use super::kusto_chart::{ChartData, KustoChartEvent, KustoChartView};
use super::*;

/// Rows a chart is drawn from at most.
const CHART_MAX_ROWS: usize = result_export::EXPORT_MAX_ROWS;

/// The view to open on a result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KustoViewKind {
    /// The chart the query asked for, else a time chart.
    Chart,
    Timeline,
    /// Group totals, by this column when given.
    Groups(Option<usize>),
}

#[derive(Default)]
pub(super) struct KustoViews {
    /// The open chart of each slot; a slot without one shows its rows.
    open: BTreeMap<usize, (Entity<KustoChartView>, Subscription)>,
    /// The chart kept in a reopened result file.
    restored: Option<RenderSpec>,
    /// The run whose chart was opened by itself, so that closing it holds.
    auto_opened: bool,
}

impl KustoViews {
    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }
}

impl ResultsView {
    /// The chart the query's `render` asked for on `slot`.
    pub(crate) fn kusto_render_spec(&self, slot: usize) -> Option<RenderSpec> {
        let index = self.result_sets.get(slot)?.index;
        self.result_visualizations
            .get(&index)
            .and_then(RenderSpec::from_visualization)
            .or_else(|| self.kusto_views.restored.clone().filter(|_| slot == 0))
    }

    /// The chart as shown now, or as asked for.
    pub(crate) fn kusto_chart_spec(&self, slot: usize, cx: &App) -> Option<RenderSpec> {
        match self.kusto_views.open.get(&slot) {
            Some((view, _)) => Some(view.read(cx).spec().clone()),
            None => self.kusto_render_spec(slot),
        }
    }

    /// The chart that takes the place of the grid, if one is open.
    pub(super) fn active_kusto_view(&self) -> Option<Entity<KustoChartView>> {
        let (view, _) = self.kusto_views.open.get(&self.active_tab)?;
        Some(view.clone())
    }

    /// Called when a run has all its rows: show what `render` asked for. A
    /// `-- sqlly` directive or a chart set up by hand goes first, and with
    /// several results stacked on one page the rows stay in view.
    pub(super) fn auto_open_kusto_chart(&mut self, cx: &mut Context<Self>) {
        if self.is_running
            || self.kusto_views.auto_opened
            || !self.has_kusto_results()
            || (self.layout_mode != LayoutMode::Tabbed && self.result_sets.len() > 1)
        {
            return;
        }
        let directive = self.view_hints.as_ref().is_some_and(|hints| {
            hints.default_view != ResultViewKind::Grid
                || hints.chart.is_some()
                || hints.pivot.is_some()
        });
        if directive {
            return;
        }
        let slots: Vec<usize> = (0..self.result_sets.len())
            .filter(|slot| !self.chart_configs.contains_key(slot))
            .filter(|slot| self.row_count_for_slot(*slot) > 0)
            .filter(|slot| self.rows_complete_for_slot(*slot))
            .filter(|slot| self.kusto_render_spec(*slot).is_some())
            .collect();
        if slots.is_empty() {
            return;
        }
        self.kusto_views.auto_opened = true;
        for slot in slots {
            self.open_kusto_view(slot, KustoViewKind::Chart, cx);
        }
    }

    pub(crate) fn open_kusto_view(
        &mut self,
        slot: usize,
        kind: KustoViewKind,
        cx: &mut Context<Self>,
    ) {
        let asked = self.kusto_render_spec(slot);
        if kind == KustoViewKind::Chart {
            match asked.as_ref().map(|spec| spec.kind) {
                Some(RenderKind::Pivot) => {
                    self.ensure_grid_for_slot(slot, cx);
                    if let Some(grid) = self.grid_views.get(slot).cloned().flatten() {
                        grid.update(cx, |table, cx| {
                            if table.pivot_state().is_none() {
                                table.enable_pivot(PivotConfig::default(), cx);
                            }
                            table.set_active_tab(GridTab::Pivot, cx);
                        });
                    }
                    return;
                }
                Some(RenderKind::Map) => {
                    let results = cx.entity();
                    cx.defer(move |cx| crate::map_view::open_for_result(&results, slot, cx));
                    return;
                }
                _ => {}
            }
        }
        let entity = cx.entity();
        let waiting = self.defer_until_spill_prefixes(
            vec![(slot, CHART_MAX_ROWS)],
            crate::localization::text("kusto_results.chart.reading_rows"),
            cx,
            move |app| {
                entity.update(app, |this, cx| this.open_kusto_view(slot, kind, cx));
            },
        );
        if waiting {
            return;
        }
        let Some(data) = self.kusto_chart_data(slot, cx) else {
            return;
        };
        // Counted without the masked columns, which the chart does not get.
        let kind = match kind {
            KustoViewKind::Groups(Some(by)) => KustoViewKind::Groups({
                let masked = self.masked_columns(slot);
                (!masked.contains(&by)).then(|| by - masked.iter().filter(|m| **m < by).count())
            }),
            kind => kind,
        };
        let can_read_full = self.can_read_full_values();
        let view = cx.new(|cx| {
            let mut view = KustoChartView::new(data, asked, can_read_full, cx);
            match kind {
                KustoViewKind::Chart => {}
                KustoViewKind::Timeline => view.show_timeline(cx),
                KustoViewKind::Groups(by) => view.show_groups(by, cx),
            }
            view
        });
        let events = cx.subscribe(
            &view,
            move |this, _, event: &KustoChartEvent, cx| match event {
                KustoChartEvent::ShowGrid => {
                    this.kusto_views.open.remove(&slot);
                    cx.notify();
                }
                KustoChartEvent::ReadFullValues => this.read_full_kusto_values(slot, cx),
            },
        );
        self.kusto_views.open.insert(slot, (view, events));
        cx.notify();
    }

    /// The rows as the grid shows them. A masked column is left out: a chart
    /// would give its values away.
    fn kusto_chart_data(&self, slot: usize, cx: &App) -> Option<ChartData> {
        let set = self.result_sets.get(slot)?;
        let (rows, truncated) = self.visible_rows_for_slot_capped(slot, CHART_MAX_ROWS, cx);
        Some(self.without_masked_columns(
            slot,
            ChartData {
                columns: set.columns.clone(),
                rows,
                zone: self.kusto_zone(slot),
                truncated: truncated || !self.rows_complete_for_slot(slot),
                cut_values: !set.truncated.is_empty(),
                filtered: self.grid_hides_rows(slot, cx),
            },
        ))
    }

    /// Whether a filter keeps rows of the result out of the chart. The chart of
    /// a result kept on disk is drawn from all of its rows.
    fn grid_hides_rows(&self, slot: usize, cx: &App) -> bool {
        if self.spill_backings.get(slot).is_some_and(Option::is_some) {
            return false;
        }
        let Some(grid) = self.grid_views.get(slot).and_then(Option::as_ref) else {
            return false;
        };
        let state = grid.read(cx).state.read(cx);
        state.display_indices.len() < state.data.rows.len()
    }

    /// Close the charts that hold other columns than they would get now. One
    /// that shows a column masked since then would keep its values in view.
    pub(super) fn close_remasked_kusto_charts(&mut self, cx: &App) {
        let mut open = std::mem::take(&mut self.kusto_views.open);
        open.retain(|slot, (view, _)| {
            self.result_sets.get(*slot).is_some_and(|set| {
                let masked = self.masked_columns(*slot);
                let shown = set.columns.iter().enumerate();
                let shown = shown.filter(|(i, _)| !masked.contains(i));
                shown.map(|(_, column)| column).eq(view.read(cx).columns())
            })
        });
        self.kusto_views.open = open;
    }

    fn kusto_zone(&self, slot: usize) -> crate::result_cell_format::ResolvedZone {
        let format = self
            .effective_formatting_for_slot(slot)
            .defaults
            .date_format;
        crate::result_cell_format::resolve_zone(format.time_zone_mode, &format.time_zone_identifier)
            .unwrap_or(crate::result_cell_format::ResolvedZone::Utc)
    }

    fn without_masked_columns(&self, slot: usize, mut data: ChartData) -> ChartData {
        let masked = self.masked_columns(slot);
        if masked.is_empty() {
            return data;
        }
        let keep: Vec<usize> = (0..data.columns.len())
            .filter(|column| !masked.contains(column))
            .collect();
        data.columns = keep.iter().map(|i| data.columns[*i].clone()).collect();
        for row in &mut data.rows {
            *row = keep
                .iter()
                .map(|i| row.get(*i).cloned().unwrap_or(CellValue::Null))
                .collect();
        }
        data
    }

    /// Only a run with one result can be matched to its rows again.
    fn can_read_full_values(&self) -> bool {
        self.result_sets.len() == 1
            && self.fk_label_services.is_some()
            && self.cli_source().is_some()
    }

    /// Run the query again, read-only, for the values the grid holds only
    /// the start of. A `make-series` array is often longer than that.
    fn read_full_kusto_values(&mut self, slot: usize, cx: &mut Context<Self>) {
        let (Some(services), Some((mut profile, query))) =
            (self.fk_label_services.clone(), self.cli_source())
        else {
            return;
        };
        let Some(view) = self
            .kusto_views
            .open
            .get(&slot)
            .map(|(view, _)| view.clone())
        else {
            return;
        };
        profile.block_all_but_select = true;
        let epoch = self.result_epoch;
        view.update(cx, |view, cx| view.set_reading_full(true, cx));
        cx.spawn(async move |this, cx| {
            let read = crate::tokio_handle()
                .spawn(async move {
                    crate::graph::expand::run_rows(&services, &profile, &query, CHART_MAX_ROWS)
                        .await
                })
                .await
                .unwrap_or_else(|error| Err(error.to_string()));
            let _ = this.update(cx, |this, cx| {
                if this.result_epoch != epoch {
                    return;
                }
                let columns = this
                    .result_sets
                    .get(slot)
                    .map(|set| set.columns.clone())
                    .unwrap_or_default();
                let found = match read {
                    Ok(found) if found.columns == columns => found,
                    Ok(_) => {
                        view.update(cx, |view, cx| view.set_reading_full(false, cx));
                        this.push_message(
                            crate::localization::text("kusto_results.chart.full_values_differ"),
                            cx,
                        );
                        return;
                    }
                    Err(error) => {
                        view.update(cx, |view, cx| view.set_reading_full(false, cx));
                        this.push_message(
                            crate::localization::format(
                                "kusto_results.chart.full_values_failed",
                                &[("error", error)],
                            ),
                            cx,
                        );
                        return;
                    }
                };
                let data = this.without_masked_columns(
                    slot,
                    ChartData {
                        truncated: found.rows.len() >= CHART_MAX_ROWS,
                        columns: found.columns,
                        rows: found.rows,
                        zone: this.kusto_zone(slot),
                        cut_values: false,
                        filtered: false,
                    },
                );
                view.update(cx, |view, cx| view.set_data(data, cx));
            });
        })
        .detach();
    }

    /// Give a reopened result file its chart back.
    pub(crate) fn restore_kusto_chart(&mut self, spec: RenderSpec, cx: &mut Context<Self>) {
        self.kusto_views.restored = Some(spec);
        self.open_kusto_view(0, KustoViewKind::Chart, cx);
    }

    /// The toolbar button that switches between rows and chart.
    pub(super) fn kusto_chart_chip(&self, entity: Entity<Self>) -> Option<gpui::AnyElement> {
        let slot = self.active_tab;
        if !self.has_kusto_results() || self.result_sets.get(slot)?.columns.is_empty() {
            return None;
        }
        let open = self.kusto_views.open.contains_key(&slot);
        let (label, tooltip) = if open {
            (
                crate::localization::text("kusto_results.toolbar.show_grid"),
                crate::localization::text("kusto_results.toolbar.show_grid_tooltip"),
            )
        } else {
            (
                crate::localization::text("kusto_results.toolbar.show_chart"),
                crate::localization::text("kusto_results.toolbar.show_chart_tooltip"),
            )
        };
        Some(render::result_toolbar_chip(
            "kusto-chart-chip",
            label.into(),
            tooltip,
            !self.is_running,
            entity,
            |this, cx| {
                let slot = this.active_tab;
                if this.kusto_views.open.remove(&slot).is_none() {
                    this.open_kusto_view(slot, KustoViewKind::Chart, cx);
                }
                cx.notify();
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_lang::sqlmodel::DatabaseType;

    fn run(
        view: &mut ResultsView,
        kind: &str,
        default_view: ResultViewKind,
        cx: &mut Context<ResultsView>,
    ) {
        let column = |name: &str, data_type: &str| ResultColumn {
            name: name.into(),
            data_type: data_type.into(),
            nullable: true,
        };
        view.set_source_db_type(DatabaseType::Kusto);
        view.set_query_sql(&format!("T | render {kind}"), cx);
        view.view_hints = Some(ResultViewHints {
            default_view,
            ..Default::default()
        });
        view.handle_event(
            QueryEvent::ResultSet {
                index: 0,
                columns: vec![column("T", "datetime"), column("n", "long")],
            },
            cx,
        );
        view.handle_event(
            QueryEvent::Rows {
                index: 0,
                rows: vec![vec![
                    CellValue::String("2024-01-01T00:00:00Z".into()),
                    CellValue::I64(1),
                ]],
            },
            cx,
        );
        view.handle_event(
            QueryEvent::Visualization {
                index: 0,
                visualization: sqlly_core::ResultVisualization {
                    kind: kind.into(),
                    raw_json: "{}".into(),
                    ..Default::default()
                },
            },
            cx,
        );
        view.handle_event(QueryEvent::Completed { elapsed_ms: 1 }, cx);
    }

    #[gpui::test]
    fn a_render_instruction_opens_its_chart(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (view, cx) = cx.add_window_view(|_, cx| ResultsView::new(cx));
        view.update(cx, |view, cx| {
            run(view, "columnchart", ResultViewKind::Grid, cx)
        });
        view.read_with(cx, |view, cx| {
            assert!(view.active_kusto_view().is_some());
            let spec = view.kusto_chart_spec(0, cx).expect("a chart");
            assert_eq!(spec.kind, RenderKind::Column);
        });
    }

    #[gpui::test]
    fn a_table_or_a_view_directive_keeps_the_rows(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (view, cx) = cx.add_window_view(|_, cx| ResultsView::new(cx));
        for (kind, default_view) in [
            ("table", ResultViewKind::Grid),
            ("timechart", ResultViewKind::Pivot),
        ] {
            view.update(cx, |view, cx| {
                view.clear(cx);
                run(view, kind, default_view, cx);
            });
            view.read_with(cx, |view, _| {
                assert!(view.active_kusto_view().is_none(), "{kind}");
            });
        }
    }

    #[gpui::test]
    fn a_masked_column_is_not_drawn(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (view, cx) = cx.add_window_view(|_, cx| ResultsView::new(cx));
        view.update(cx, |view, cx| {
            run(view, "table", ResultViewKind::Grid, cx);
            view.suggested_mask_accepted = vec![HashSet::from([1])];
            let data = view.kusto_chart_data(0, cx).expect("a result");
            let names: Vec<&str> = data.columns.iter().map(|c| c.name.as_str()).collect();
            assert_eq!(names, ["T"]);
            assert!(data.rows.iter().all(|row| row.len() == 1));
        });
    }

    #[gpui::test]
    fn full_values_are_not_offered_past_a_filter(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (view, cx) = cx.add_window_view(|_, cx| ResultsView::new(cx));
        view.update(cx, |view, cx| {
            run(view, "table", ResultViewKind::Grid, cx);
            view.ensure_grid_for_slot(0, cx);
            for filtered in [false, true] {
                if filtered {
                    let grid = view.grid_views[0].clone().expect("a grid");
                    let state = grid.read(cx).state.clone();
                    state.update(cx, |state, _| state.display_indices = Default::default());
                }
                let mut data = view.kusto_chart_data(0, cx).expect("a result");
                assert_eq!(data.filtered, filtered);
                data.cut_values = true;
                let chart = cx.new(|cx| KustoChartView::new(data, None, true, cx));
                assert_eq!(chart.read(cx).offers_full_values(), !filtered);
            }
        });
    }

    #[gpui::test]
    fn an_open_chart_closes_when_a_column_it_shows_is_masked(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (view, cx) = cx.add_window_view(|_, cx| ResultsView::new(cx));
        view.update(cx, |view, cx| {
            view.masking_rules = Some(crate::masking_rules::MaskingRules::default());
            let formats = crate::preferences::ResultFormattingPreferences::default();
            view.formatting = Some(formats.clone());
            run(view, "columnchart", ResultViewKind::Grid, cx);
            view.set_formatting(formats, cx);
            assert!(view.active_kusto_view().is_some(), "no mask changed");

            view.mask_column_here("n", cx);
            assert!(view.active_kusto_view().is_none());
            view.open_kusto_view(0, KustoViewKind::Chart, cx);
            let chart = view.active_kusto_view().expect("opened again");
            let names: Vec<&str> = chart
                .read(cx)
                .columns()
                .iter()
                .map(|c| c.name.as_str())
                .collect();
            assert_eq!(names, ["T"]);
        });
    }
}
