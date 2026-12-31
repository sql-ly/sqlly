//! What a tile draws: the chart specification for a result, a stat's
//! figures, and a table with its conditional formatting.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{App, Bounds, Entity, Hsla, Pixels};
use sqlly_core::{CellValue, ResultColumn};
use sqlly_datatable::{
    ConditionalCondition, ConditionalKind, ConditionalRule, ConditionalStyle, ContextMenuProvider,
    RgbaColor, SqllyDataTable,
};
use sqlly_kusto::RawTable;
use sqlly_kusto::dashboard::{
    ApplyTo, ColorRule, Condition, ConditionOp, RuleColor, RuleKind, Theme as RuleTheme, Tile,
    Visual, cell_text, matching_rule,
};
use sqlly_services::notebook::cells::spec::category_label;
use sqlly_services::report::ReportLabels;
use sqlly_services::report::chart::{
    BarMode, ChartKind, ChartSpec, Encoding, Orientation, ReferenceLine,
};
use sqlly_services::report::doc::{Completeness, TableBlock, TableColumn};
use sqlly_services::report::format::ColumnKind;
use sqlly_services::report::svg::{ChartOptions, Scene, render_chart, to_svg};
use sqlly_services::report::theme::{ReportTheme, Rgb};

use crate::localization;
use crate::notebook::visual::image::{CachedImage, report_theme};
use crate::theme::Theme;

/// The kind of a Kusto type; the report code knows SQL's names.
fn kind_of(data_type: &str) -> ColumnKind {
    match data_type.to_ascii_lowercase().as_str() {
        "long" => ColumnKind::Integer,
        "dynamic" => ColumnKind::Json,
        "timespan" | "string" => ColumnKind::Text,
        other => ColumnKind::infer(other),
    }
}

fn is_number(column: &ResultColumn) -> bool {
    kind_of(&column.data_type).is_numeric()
}

fn is_time(column: &ResultColumn) -> bool {
    kind_of(&column.data_type).is_temporal()
}

/// The chart a tile asks for over `table`. A column the tile does not name
/// is chosen from the result: time or the first label across, every number
/// up, and the next label as the series.
///
/// Where the query's own `render` should decide instead, this is the place:
/// a specification read from the result would replace the one built here.
pub(super) fn chart_spec(tile: &Tile, table: &RawTable) -> ChartSpec {
    let options = &tile.options;
    let columns = &table.columns;
    let (kind, mode, orientation) = match tile.visual {
        Visual::Area => (ChartKind::Area, BarMode::Grouped, Orientation::Vertical),
        Visual::StackedArea => (ChartKind::Area, BarMode::Stacked, Orientation::Vertical),
        Visual::Column => (ChartKind::Bar, BarMode::Grouped, Orientation::Vertical),
        Visual::StackedColumn => (ChartKind::Bar, BarMode::Stacked, Orientation::Vertical),
        Visual::Bar => (ChartKind::Bar, BarMode::Grouped, Orientation::Horizontal),
        Visual::StackedBar => (ChartKind::Bar, BarMode::Stacked, Orientation::Horizontal),
        Visual::Scatter => (ChartKind::Scatter, BarMode::Grouped, Orientation::Vertical),
        Visual::Pie => (ChartKind::Pie, BarMode::Grouped, Orientation::Vertical),
        Visual::Donut => (ChartKind::Donut, BarMode::Grouped, Orientation::Vertical),
        Visual::Heatmap => (ChartKind::Heatmap, BarMode::Grouped, Orientation::Vertical),
        Visual::Funnel => (ChartKind::Funnel, BarMode::Grouped, Orientation::Vertical),
        Visual::TimeChart
        | Visual::Line
        | Visual::Table
        | Visual::Stat
        | Visual::MultiStat
        | Visual::Markdown => (ChartKind::Line, BarMode::Grouped, Orientation::Vertical),
    };
    let first = |wanted: &dyn Fn(&ResultColumn) -> bool| {
        columns.iter().find(|c| wanted(c)).map(|c| c.name.clone())
    };
    let label = |c: &ResultColumn| !is_number(c);
    let x = options.x.clone().or_else(|| match tile.visual {
        Visual::Scatter => first(&is_time).or_else(|| first(&is_number)),
        Visual::TimeChart | Visual::Line | Visual::Area | Visual::StackedArea => {
            first(&is_time).or_else(|| first(&label))
        }
        _ => first(&label),
    });
    let x = x.or_else(|| columns.first().map(|c| c.name.clone()));
    let other_than_x = |c: &ResultColumn| x.as_deref() != Some(c.name.as_str());
    let one_series = matches!(
        tile.visual,
        Visual::Pie | Visual::Donut | Visual::Funnel | Visual::Heatmap
    );
    let mut y = options.y.clone();
    if tile.visual == Visual::Heatmap
        && let Some(value) = &options.value
    {
        y = vec![value.clone()];
    }
    if y.is_empty() {
        y = columns
            .iter()
            .filter(|c| is_number(c) && other_than_x(c))
            .map(|c| c.name.clone())
            .collect();
    }
    if one_series {
        y.truncate(1);
    }
    let series = match tile.visual {
        Visual::Pie | Visual::Donut | Visual::Funnel => None,
        _ => options.series.clone().or_else(|| {
            first(&|c| label(c) && other_than_x(c) && !is_time(c) && !y.contains(&c.name))
        }),
    };

    let mut spec = ChartSpec::new(kind);
    spec.x = x.map(Encoding::new);
    spec.y = y.into_iter().map(Encoding::new).collect();
    spec.series = series.map(Encoding::new);
    spec.bar_mode = mode;
    spec.orientation = orientation;
    spec.x_axis.title = options.x_title.clone();
    spec.y_axis.title = options.y_title.clone();
    spec.y_axis.min = options.y_min;
    spec.y_axis.max = options.y_max;
    spec.show_legend = !options.hide_legend;
    spec.reference_lines = options
        .lines
        .iter()
        .map(|value| ReferenceLine {
            value: *value,
            label: None,
            status: None,
        })
        .collect();
    spec
}

fn table_block(table: &RawTable) -> TableBlock {
    let columns = table
        .columns
        .iter()
        .map(|c| {
            let mut column = TableColumn::new(c.name.clone(), c.data_type.clone());
            column.kind = Some(kind_of(&c.data_type));
            column
        })
        .collect();
    let mut block = TableBlock::new(columns, table.rows.clone());
    if table.truncated {
        block.completeness = Completeness::Truncated {
            cap: table.rows.len() as u64,
        };
    }
    block
}

/// What was last drawn for one result. Dropped with the result, so an old
/// picture is never put under a new one.
#[derive(Default)]
pub(super) struct Drawing {
    pub grid: Option<(String, Entity<SqllyDataTable>)>,
    scene: Option<(String, Arc<Scene>)>,
    image: CachedImage,
    /// Categories folded into "Other".
    pub folded: usize,
    /// Points, bars or tiles that are not drawn.
    pub left_out: usize,
    /// Rows at the same point were summed.
    pub added_up: bool,
    pub bounds: Rc<Cell<Bounds<Pixels>>>,
}

/// The report colours with the app theme's text and lines over the tile's own
/// background. The report code knows one light and one dark theme.
fn tile_theme() -> ReportTheme {
    let background = Theme::panel_bg();
    let solid = |color: Hsla| {
        let color = gpui::Rgba::from(background.blend(color));
        let byte = |part: f32| (part * 255.0).round() as u8;
        Rgb(byte(color.r), byte(color.g), byte(color.b))
    };
    ReportTheme {
        background: solid(background),
        surface: solid(Theme::row_alt()),
        text: solid(Theme::text()),
        text_dim: solid(Theme::text_dim()),
        border: solid(Theme::control_border()),
        grid: solid(Theme::border()),
        ..report_theme().clone()
    }
}

impl Drawing {
    pub fn chart(
        &mut self,
        tile: &Tile,
        table: &RawTable,
        width: f32,
        height: f32,
        scale: f32,
    ) -> Result<Arc<gpui::Image>, String> {
        let width = (width / 20.0).floor().max(6.0) * 20.0;
        let height = height.round().max(60.0);
        let options = serde_json::to_string(&(tile.visual, &tile.options)).unwrap_or_default();
        let theme = tile_theme();
        let key = format!("{width}x{height} {theme:?} {options}");
        if self.scene.as_ref().is_none_or(|(drawn, _)| *drawn != key) {
            let labels = ReportLabels::resolve(sqlly_i18n::try_text);
            let drawn = render_chart(
                &chart_spec(tile, table),
                &table_block(table),
                ChartOptions::new(&theme, &labels).size(width, height),
            );
            self.folded = drawn.capped_categories;
            self.left_out = drawn.left_out;
            self.added_up = drawn.added_up;
            let mut scene = drawn.scene;
            // The tile's own colour shows through.
            scene.background = None;
            self.scene = Some((key.clone(), Arc::new(scene)));
        }
        let scene = self.scene.as_ref().map(|(_, scene)| scene.clone());
        let id = tile.id.clone();
        self.image
            .get(key, scale, move || {
                scene.map(|s| to_svg(&s, &id)).unwrap_or_default()
            })
            .ok_or_else(|| self.image.error.clone().unwrap_or_default())
    }

    /// The label under the pointer.
    pub fn label_at(&self, position: gpui::Point<Pixels>) -> Option<String> {
        let (_, scene) = self.scene.as_ref()?;
        let bounds = self.bounds.get();
        let (x, y) = crate::notebook::visual::chart::scene_point(
            scene,
            f32::from(bounds.size.width),
            f32::from(bounds.size.height),
            f32::from(position.x - bounds.origin.x),
            f32::from(position.y - bounds.origin.y),
        )?;
        scene.hit_test(x, y).map(str::to_string)
    }
}

/// The value behind a chart label: the label may be written differently
/// from the cell. "Other" stands for no single value and gives `None`.
pub(super) fn value_of_label(table: &RawTable, column: &str, label: &str) -> Option<String> {
    let at = table.column(&[column])?;
    table
        .rows
        .iter()
        .filter_map(|row| row.get(at))
        .find(|cell| category_label(cell, None) == label)
        .and_then(cell_text)
}

/// The column a stat shows.
pub(super) fn stat_column(tile: &Tile, table: &RawTable) -> Option<usize> {
    match &tile.options.value {
        Some(name) => table.column(&[name]),
        None => table
            .columns
            .iter()
            .position(is_number)
            .or_else(|| (!table.columns.is_empty()).then_some(0)),
    }
}

/// A cell the way a person reads it.
pub(super) fn figure(cell: Option<&CellValue>) -> String {
    match cell {
        Some(CellValue::I64(n)) => localization::count(*n),
        Some(CellValue::F64(f)) => {
            let decimals = match f.abs() {
                a if a >= 1_000.0 => 0,
                a if a >= 1.0 => super::board::decimals(*f),
                _ if f.fract() == 0.0 => 0,
                _ => super::board::decimals(*f).max(4),
            };
            localization::decimal(*f, decimals)
        }
        Some(cell) => cell_text(cell).unwrap_or_else(|| "–".to_string()),
        None => "–".to_string(),
    }
}

pub(super) fn rule_color(color: RuleColor) -> Hsla {
    match color {
        RuleColor::Red => Theme::error(),
        RuleColor::Yellow => Theme::warning(),
        RuleColor::Green => Theme::success(),
        RuleColor::Blue => Theme::info(),
    }
}

fn rgba(color: Hsla) -> RgbaColor {
    let color = gpui::Rgba::from(color);
    RgbaColor::new(color.r, color.g, color.b, color.a)
}

fn style(color: Option<RuleColor>, bold: bool) -> ConditionalStyle {
    let color = color.map(rule_color);
    if bold {
        ConditionalStyle {
            foreground: None,
            background: color.map(|c| rgba(c.opacity(0.4))),
            bold: true,
        }
    } else {
        ConditionalStyle {
            foreground: color.map(rgba),
            background: color.map(|c| rgba(c.opacity(0.12))),
            bold: false,
        }
    }
}

/// The grid's own condition for `condition`, when it has one with the same
/// meaning.
fn native(condition: &Condition, column: &ResultColumn) -> Option<ConditionalCondition> {
    let value = condition.values.first()?;
    if !is_number(column) || kind_of(&column.data_type) == ColumnKind::Decimal {
        return None;
    }
    let value: f64 = value.trim().parse().ok()?;
    Some(match condition.op {
        ConditionOp::Greater => ConditionalCondition::GreaterThan(value),
        ConditionOp::Less => ConditionalCondition::LessThan(value),
        ConditionOp::AtLeast => ConditionalCondition::Between(value, f64::INFINITY),
        ConditionOp::AtMost => ConditionalCondition::Between(f64::NEG_INFINITY, value),
        ConditionOp::Equal => ConditionalCondition::Between(value, value),
        ConditionOp::Between => {
            let last: f64 = condition.values.get(1)?.trim().parse().ok()?;
            if last < value {
                return None;
            }
            ConditionalCondition::Between(value, last)
        }
        ConditionOp::NotEqual => return None,
    })
}

/// Colours from low to high.
fn ramp(theme: RuleTheme, reverse: bool) -> (Hsla, Hsla, Hsla) {
    let pale = |c: Hsla| c.opacity(0.08);
    let mid = |c: Hsla| c.opacity(0.28);
    let full = |c: Hsla| c.opacity(0.5);
    let (low, middle, high) = match theme {
        RuleTheme::TrafficLights => (
            full(Theme::success()),
            full(Theme::warning()),
            full(Theme::error()),
        ),
        RuleTheme::Cold => (pale(Theme::info()), mid(Theme::info()), full(Theme::info())),
        RuleTheme::Warm => (
            pale(Theme::warning()),
            full(Theme::warning()),
            full(Theme::error()),
        ),
        RuleTheme::Blue => (pale(Theme::info()), mid(Theme::info()), full(Theme::info())),
        RuleTheme::Red => (
            pale(Theme::error()),
            mid(Theme::error()),
            full(Theme::error()),
        ),
        RuleTheme::Yellow => (
            pale(Theme::warning()),
            mid(Theme::warning()),
            full(Theme::warning()),
        ),
    };
    if reverse {
        (high, middle, low)
    } else {
        (low, middle, high)
    }
}

fn blend(a: Hsla, b: Hsla, t: f32) -> RgbaColor {
    let (a, b) = (rgba(a), rgba(b));
    let at = |a: f32, b: f32| a + (b - a) * t;
    RgbaColor::new(at(a.r, b.r), at(a.g, b.g), at(a.b, b.b), at(a.a, b.a))
}

const BANDS: usize = 12;

fn color_by_value(
    table: &RawTable,
    column: &ResultColumn,
    (theme, reverse): (RuleTheme, bool),
    (min, max): (Option<f64>, Option<f64>),
) -> Vec<ConditionalRule> {
    let numbers =
        || (0..table.rows.len()).filter_map(|row| table.number(row, &[column.name.as_str()]));
    let low = min.or_else(|| numbers().reduce(f64::min));
    let high = max.or_else(|| numbers().reduce(f64::max));
    let (Some(low), Some(high)) = (low, high) else {
        return Vec::new();
    };
    if low >= high {
        return Vec::new();
    }
    let (first, middle, last) = ramp(theme, reverse);
    let step = (high - low) / BANDS as f64;
    (0..BANDS)
        .map(|band| {
            let from = if band == 0 {
                f64::NEG_INFINITY
            } else {
                low + step * band as f64
            };
            let to = if band + 1 == BANDS {
                f64::INFINITY
            } else {
                low + step * (band + 1) as f64
            };
            let t = band as f32 / (BANDS - 1) as f32;
            let color = if t < 0.5 {
                blend(first, middle, t * 2.0)
            } else {
                blend(middle, last, t * 2.0 - 1.0)
            };
            ConditionalRule {
                column: column.name.clone(),
                kind: ConditionalKind::Rule {
                    condition: ConditionalCondition::Between(from, to),
                    style: ConditionalStyle {
                        foreground: None,
                        background: Some(color),
                        bold: false,
                    },
                },
            }
        })
        .collect()
}

/// A rule the grid can apply by itself: one condition on the cell it
/// colours.
fn native_rule(rule: &ColorRule, table: &RawTable) -> Option<Vec<ConditionalRule>> {
    let column_of = |name: &Option<String>| match name {
        Some(name) => table.column(&[name]).map(|i| &table.columns[i]),
        None => table.columns.iter().find(|c| is_number(c)),
    };
    match &rule.kind {
        RuleKind::Value {
            column,
            theme,
            min,
            max,
            reverse,
        } => Some(
            column_of(column)
                .map(|c| color_by_value(table, c, (*theme, *reverse), (*min, *max)))
                .unwrap_or_default(),
        ),
        RuleKind::Condition {
            conditions,
            color,
            bold,
            tag,
            ..
        } => {
            let ApplyTo::Column(target) = &rule.apply else {
                return None;
            };
            let [condition] = conditions.as_slice() else {
                return None;
            };
            let column = column_of(&condition.column)?;
            let same = target
                .as_ref()
                .is_none_or(|t| t.eq_ignore_ascii_case(&column.name));
            if !same || !tag.trim().is_empty() {
                return None;
            }
            Some(vec![ConditionalRule {
                column: column.name.clone(),
                kind: ConditionalKind::Rule {
                    condition: native(condition, column)?,
                    style: style(*color, *bold),
                },
            }])
        }
    }
}

/// The table and grid rules for a tile's conditional formatting. Rules about
/// whole rows, several columns or text get a column of their own in front,
/// which names the rule each row falls under.
pub(super) fn formatted(tile: &Tile, table: &RawTable) -> (RawTable, Vec<ConditionalRule>) {
    let main = table.columns.iter().position(is_number).unwrap_or(0);
    let mut native = Vec::new();
    let mut listed: Vec<ColorRule> = Vec::new();
    for rule in &tile.color_rules {
        match native_rule(rule, table) {
            // The last rule wins on a dashboard, the first one in the grid.
            Some(rules) => native.splice(0..0, rules).for_each(drop),
            None => listed.push(rule.clone()),
        }
    }
    let mut table = table.clone();
    if listed.is_empty() {
        return (table, native);
    }
    let mut heading = localization::text("kusto_studio.dashboards.tile.rule_column");
    while table.column(&[&heading]).is_some() {
        heading.push('*');
    }
    let name_of = |index: usize, rule: &ColorRule| match &rule.kind {
        RuleKind::Condition { tag, .. } if !tag.trim().is_empty() => tag.trim().to_string(),
        _ if !rule.name.trim().is_empty() => rule.name.trim().to_string(),
        _ => localization::format(
            "kusto_studio.dashboards.tile.rule_number",
            &[("number", (index + 1).to_string())],
        ),
    };
    let names: Vec<String> = listed
        .iter()
        .enumerate()
        .map(|(i, rule)| name_of(i, rule))
        .collect();
    let cells: Vec<CellValue> = (0..table.rows.len())
        .map(|row| {
            matching_rule(&listed, &table, row, main)
                .and_then(|hit| listed.iter().position(|r| std::ptr::eq(r, hit)))
                .map_or(CellValue::Null, |i| CellValue::String(names[i].clone()))
        })
        .collect();
    for (row, cell) in table.rows.iter_mut().zip(cells) {
        row.insert(0, cell);
    }
    table.columns.insert(
        0,
        ResultColumn {
            name: heading.clone(),
            data_type: "string".to_string(),
            nullable: true,
        },
    );
    for (rule, name) in listed.iter().zip(&names) {
        if let RuleKind::Condition { color, bold, .. } = &rule.kind {
            native.push(ConditionalRule {
                column: heading.clone(),
                kind: ConditionalKind::Rule {
                    condition: ConditionalCondition::EqualsText(name.clone()),
                    style: style(*color, *bold),
                },
            });
        }
    }
    (table, native)
}

/// A grid over a tile's result with its formatting. `menu` replaces the
/// grid's own right-click menu; it gets the table as the grid shows it.
pub(super) fn grid<M: ContextMenuProvider>(
    tile: &Tile,
    table: &RawTable,
    menu: impl FnOnce(&RawTable) -> Option<M>,
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    let (table, rules) = formatted(tile, table);
    let columns = crate::tool_dialog::figure_columns(&table.columns);
    let grid = match menu(&table) {
        Some(menu) => crate::tool_dialog::build_result_grid_with_menu_from_slices(
            &columns,
            &table.rows,
            menu,
            cx,
        ),
        None => crate::tool_dialog::build_result_grid_from_slices(&columns, &table.rows, cx),
    }?;
    let state = grid.read(cx).state.clone();
    state.update(cx, |state, cx| {
        let mut config = state.config.clone();
        config.conditional_rules = rules;
        state.set_config(config);
        cx.notify();
    });
    Some(grid)
}
