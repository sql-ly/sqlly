//! What a tile draws from the data it holds.
//!
//! A chart the results grid knows is drawn live, with its hover values; every
//! other one, and everything that leaves the app, comes from the report
//! renderer.

use std::hash::{Hash, Hasher};
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{AnyElement, App, Entity, Window, div, img, px};
use sqlly_core::ResultColumn;
use sqlly_datatable::{ChartCanvas, ChartConfig, ChartState, SqllyDataTable};
use sqlly_services::boards::present::{chart_of, figure_text};
use sqlly_services::boards::run::{TileData, figure};
use sqlly_services::boards::{Tile, TileView};
use sqlly_services::report::ReportLabels;
use sqlly_services::report::doc::TableBlock;
use sqlly_services::report::svg::{ChartOptions, chart_svg};
use sqlly_services::tool_read::ToolTable;

use super::super::kit;
use crate::localization::{count, format, message, text};
use crate::notebook::visual::chart_map::live_plan;
use crate::notebook::visual::image::{CachedImage, is_dark, report_theme};
use crate::result_chart::{chart_comment_body, parse_chart_body};
use crate::theme::Theme;

/// Height of a chart or table (logical pixels before UI scaling).
const BODY: f32 = 260.0;

/// A tile's drawing, kept until its data or view changes.
#[derive(Default)]
pub struct Picture {
    key: u64,
    canvas: Option<Entity<ChartCanvas>>,
    image: CachedImage,
    grid: Option<Entity<SqllyDataTable>>,
}

pub fn columns_of(table: &TableBlock) -> Vec<ResultColumn> {
    table
        .columns
        .iter()
        .map(|c| ResultColumn {
            name: c.name.clone(),
            data_type: c.data_type.clone(),
            nullable: true,
        })
        .collect()
}

/// Everything the drawing depends on besides the size of the tile.
fn key_of(tile: &Tile, data: &Arc<TileData>) -> u64 {
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    data.key.hash(&mut hash);
    data.hidden.hash(&mut hash);
    data.read_at.hash(&mut hash);
    serde_json::to_string(&tile.view)
        .unwrap_or_default()
        .hash(&mut hash);
    tile.title.hash(&mut hash);
    tile.wide.hash(&mut hash);
    is_dark().hash(&mut hash);
    Theme::font_size().to_bits().hash(&mut hash);
    crate::localization::current_language()
        .code()
        .hash(&mut hash);
    // Never the default of an empty picture.
    hash.finish().max(1)
}

impl Picture {
    /// The body of `tile` showing `data`.
    pub fn body(
        &mut self,
        tile: &Tile,
        data: &Arc<TileData>,
        window: &Window,
        cx: &mut App,
    ) -> AnyElement {
        let s = Theme::scaled;
        let key = key_of(tile, data);
        let changed = key != self.key;
        if changed {
            *self = Self {
                key,
                ..Self::default()
            };
        }
        match &tile.view {
            TileView::Figure {
                column,
                aggregate,
                format,
            } => {
                let value = figure(data, column.as_deref(), *aggregate);
                let (words, tint) = match figure_text(&value, format) {
                    Ok(number) => (number, Theme::text()),
                    Err(why) => (message(why), Theme::text_dim()),
                };
                div()
                    .py(px(s(12.0)))
                    .text_size(px(Theme::font_size_ratio(2.2)))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(tint)
                    .child(words)
                    .into_any_element()
            }
            TileView::Table { rows } => {
                if changed {
                    let table = ToolTable {
                        columns: columns_of(&data.table),
                        rows: data.table.rows.iter().take(*rows).cloned().collect(),
                        truncated: false,
                    };
                    self.grid = kit::grid(&table, cx);
                }
                let (shown, all) = (data.table.rows.len().min(*rows), data.table.rows.len());
                div()
                    .flex()
                    .flex_col()
                    .gap(px(s(4.0)))
                    .child(match &self.grid {
                        Some(grid) => div()
                            .h(px(s(BODY)))
                            .w_full()
                            .child(grid.clone())
                            .into_any_element(),
                        None => dim(text("workbench.boards.no_columns")),
                    })
                    .when(shown < all, |d| {
                        d.child(dim(format(
                            "workbench.boards.rows_shown",
                            &[("shown", count(shown)), ("all", count(all))],
                        )))
                    })
                    .into_any_element()
            }
            TileView::Chart {
                chart,
                grid_directive,
            } => {
                if data.table.rows.is_empty() {
                    return dim(text("workbench.boards.no_rows"));
                }
                let chart = chart_of(tile, chart, &data.table);
                if changed {
                    self.canvas = live(&chart, grid_directive.as_deref(), &data.table, cx);
                }
                let frame = div().h(px(s(BODY))).w_full();
                if let Some(canvas) = &self.canvas {
                    return frame.child(canvas.clone()).into_any_element();
                }
                let image = self.image.get(key, window.scale_factor(), || {
                    let labels = ReportLabels::resolve(sqlly_i18n::try_text);
                    let width = if tile.wide { 1_200.0 } else { 600.0 };
                    let options = ChartOptions::new(report_theme(), &labels).size(width, BODY);
                    let id = format!("tile-{}", tile.id.simple());
                    chart_svg(&chart, &data.table, options, &id)
                });
                match image {
                    Some(image) => frame
                        .child(img(image).size_full().object_fit(gpui::ObjectFit::Contain))
                        .into_any_element(),
                    None => dim(self.image.error.clone().unwrap_or_default()),
                }
            }
        }
    }
}

/// The live chart, when the grid can draw all of what the tile asks for.
fn live(
    chart: &sqlly_services::report::ChartSpec,
    grid_directive: Option<&str>,
    table: &TableBlock,
    cx: &mut App,
) -> Option<Entity<ChartCanvas>> {
    let columns = columns_of(table);
    // A chart from the results grid keeps every setting it had there.
    let from_grid: Option<ChartConfig> = grid_directive
        .and_then(chart_comment_body)
        .and_then(|body| parse_chart_body(body).ok())
        .and_then(|spec| spec.chart_config(&columns));
    let (columns, rows, config) = match from_grid {
        Some(config) => (columns, table.rows.clone(), config),
        None => {
            let plan = live_plan(chart, &columns, &table.rows).ok()?;
            (plan.columns, plan.rows, plan.config)
        }
    };
    let width = columns.len();
    let columns: Vec<sqlly_datatable::Column> = columns
        .iter()
        .map(|column| crate::grid_bridge::convert_column(None, column))
        .collect();
    let rows: Vec<Vec<sqlly_datatable::CellValue>> = rows
        .into_iter()
        .map(|row| {
            let mut cells: Vec<sqlly_datatable::CellValue> = row
                .into_iter()
                .take(width)
                .map(crate::grid_bridge::convert_cell_owned)
                .collect();
            cells.resize(width, sqlly_datatable::CellValue::None);
            cells
        })
        .collect();
    let theme = crate::grid_bridge::build_grid_theme();
    let font_size = Theme::font_size();
    let state = cx.new(|cx| {
        let focus = cx.focus_handle();
        ChartState::new(
            columns,
            Arc::new(rows),
            ChartConfig {
                // There is no grid behind a tile to go to.
                navigate_on_click: false,
                ..config
            },
            theme,
            false,
            font_size,
            focus,
        )
    });
    Some(cx.new(|_| ChartCanvas::new(state)))
}

pub fn dim(words: String) -> AnyElement {
    div()
        .text_size(px(Theme::font_size_ratio(0.85)))
        .text_color(Theme::text_dim())
        .child(words)
        .into_any_element()
}
