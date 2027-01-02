//! From a run to what may be published.
//!
//! The model starts empty. A cell gets in when the author listed it and it is
//! not collapsed, a column when the author listed it and the masking rules
//! let it through. Everything else is reported in [`Manifest::held`] by name,
//! never by value.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlly_core::{CellValue, MaskingOverrides, ResultColumn};

use super::labels::PublishLabels;
use super::spec::{
    Brand, CellChoice, Layout, PublishSpec, SpecError, Takeaway, columns_used, shows_part,
    source_of,
};
use super::takeaway;
use super::trace::{Tracer, asked_masks, asks_for_pivot, reorders_rows};
use crate::analytics::kpi::{Aggregate, Comparison, ValueSource};
use crate::masking::MaskingRules;
use crate::notebook::cells::kpi::{KpiCellSpec, evaluate, kpi_block};
use crate::notebook::cells::output_view;
use crate::notebook::references::{RefTarget, find_references};
use crate::notebook::run_record::{RedactedParam, doc_hash};
use crate::notebook::{
    Cell, CellKind, CellOutput, Dialects, NotebookDoc, ParamType, ParamValue, Provenance,
    ResolvedParams, SourceLanguage, params,
};
use crate::notebook_security::redact::mask_secrets;
use crate::report::ReportLabels;
use crate::report::doc::{ChartBlock, Completeness, KpiBlock, TableBlock, TableColumn};
use crate::report::format::NumberStyle;
use crate::report::from_notebook::chart_spec;
use crate::report::markdown::{self, Inline, MdBlock};

pub struct BuildInput<'a> {
    pub doc: &'a NotebookDoc,
    pub outputs: &'a BTreeMap<String, CellOutput>,
    /// The hash of the notebook the outputs came from
    /// (`RunRecord::doc_hash`).
    pub run_doc_hash: &'a str,
    pub spec: &'a PublishSpec,
    pub dialects: &'a Dialects,
    /// The values the run used; see [`params_of_run`].
    pub params: &'a ResolvedParams,
    pub rules: &'a MaskingRules,
    /// Per cell id, the masking of the connection it ran on.
    pub overrides: &'a BTreeMap<String, MaskingOverrides>,
    /// Columns the Settings of the app show masked, by name; see
    /// [`mask_formats`].
    pub masks: &'a [String],
    pub labels: &'a PublishLabels,
    pub report_labels: &'a ReportLabels,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BuildError {
    #[error(transparent)]
    Spec(#[from] SpecError),
    /// The columns of a result can only be traced through the text that made
    /// it.
    #[error("the notebook changed since this run; run it again")]
    NotebookChanged,
    #[error("nothing in this report can be published")]
    Nothing,
    /// The name of a chosen cell whose own grid leaves out rows.
    #[error(
        "the cell {0:?} hides rows with a search or filter in the notebook, and a report would show them; put the condition in the query, or leave the cell out"
    )]
    HidesRows(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HeldReason {
    /// A masking rule, a secret-like name, or a masked column behind it.
    Masked,
    /// From a document store, whose statements are not followed: with masking
    /// on, nothing of it leaves.
    MaskingIsOn,
    /// Where the values come from could not be followed.
    Untraced,
    /// The author did not list it.
    NotListed,
    /// Not listed, and it could not be: its grid leaves out rows.
    HidesRows,
    /// The cell is collapsed in the notebook.
    Collapsed,
    /// A listed column the result no longer has.
    Gone,
    /// No kept result for the cell, or it could not be computed from what may
    /// be shown.
    NoResult,
    /// A chart or KPI that needs a column which is held back.
    NeedsHeld,
    /// A kind of cell a report does not show.
    Unsupported,
    /// Markdown that quotes a query.
    QuotesSql,
    /// A picker for a column no shown table has.
    FilterNotShown,
    /// A parameter that is sensitive, or not allowed in links.
    ParameterClosed,
}

impl HeldReason {
    /// The English text, for the command line.
    pub fn text(self) -> &'static str {
        match self {
            Self::Masked => "masked",
            Self::MaskingIsOn => "hidden because masking is on",
            Self::Untraced => "its source could not be traced",
            Self::NotListed => "not chosen",
            Self::HidesRows => "hides rows with a search or filter",
            Self::Collapsed => "collapsed in the notebook",
            Self::Gone => "no longer in the result",
            Self::NoResult => "no result to show",
            Self::NeedsHeld => "needs a column that is held back",
            Self::Unsupported => "this kind of cell is not published",
            Self::QuotesSql => "quotes a query",
            Self::FilterNotShown => "no shown table has this column",
            Self::ParameterClosed => "sensitive, or not allowed in links",
        }
    }
}

/// Something that stays here, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Held {
    /// The cell's name; `None` for a filter or parameter.
    pub cell: Option<String>,
    /// The column, filter or parameter; `None` for a whole cell.
    pub name: Option<String>,
    pub reason: HeldReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ManifestCell {
    pub name: String,
    pub kind: &'static str,
    /// Columns whose rows are in the page.
    pub columns: Vec<String>,
    /// Columns only read to draw a chart or compute a KPI.
    pub drawn_from: Vec<String>,
    pub rows: usize,
    /// Rows the query gave, when more than `rows`.
    pub of: Option<u64>,
    /// The notebook sorts or groups them; here they are as the query gave them.
    pub unsorted: bool,
    /// The query asks for a pivot; here are its rows.
    pub unpivoted: bool,
}

/// Exactly what the page holds, and what was kept out of it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct Manifest {
    pub title: String,
    pub brand: String,
    pub as_of: Option<DateTime<Utc>>,
    pub cells: Vec<ManifestCell>,
    pub filters: Vec<String>,
    pub parameters: Vec<String>,
    pub held: Vec<Held>,
}

impl Manifest {
    pub fn rows(&self) -> u64 {
        self.cells.iter().map(|c| c.rows as u64).sum()
    }
}

/// A KPI the page can compute again from the rows of a shown table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveValue {
    pub column: Option<String>,
    pub aggregate: &'static str,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Tile {
    pub block: KpiBlock,
    pub live: Option<LiveValue>,
}

/// One per shown cell; tables dominate, and there are few of them.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum View {
    Markdown(String),
    Table(TableBlock),
    Chart(ChartBlock),
    Kpis(Vec<Tile>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub title: String,
    pub view: View,
    /// The query cell the rows came from.
    pub source: Option<String>,
    pub takeaway: Option<String>,
    /// The notebook's table has a sort or grouping that is not applied here.
    pub unsorted: bool,
    /// The query asks for a pivot, which is not made here.
    pub unpivoted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShownParameter {
    pub name: String,
    pub label: String,
    pub value: String,
}

/// A report with nothing in it that may not leave.
#[derive(Debug, Clone, PartialEq)]
pub struct Published {
    pub title: String,
    pub layout: Layout,
    pub brand: Brand,
    pub items: Vec<Item>,
    /// Column names that get a picker.
    pub filters: Vec<String>,
    pub parameters: Vec<ShownParameter>,
    pub as_of: Option<DateTime<Utc>>,
    pub manifest: Manifest,
}

/// The columns with a Mask format in `text`, the app's file of result
/// formats. A name with its table (`people.card`) counts for the column on
/// any table, since a report does not always know the table.
pub fn mask_formats(text: &str) -> Result<Vec<String>, String> {
    let file: serde_json::Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let Some(formats) = file.get("columnOverrides") else {
        return Ok(Vec::new());
    };
    let formats = formats
        .as_object()
        .ok_or_else(|| "columnOverrides is not a list of columns".to_string())?;
    let mut out = Vec::new();
    for (name, format) in formats {
        if format["kind"] == "mask" {
            out.push(name.clone());
            if let Some((_, column)) = name.rsplit_once('.') {
                out.push(column.to_string());
            }
        }
    }
    Ok(out)
}

/// The values a recorded run used. A redacted one was not recorded; it stands
/// as NULL; a column made from it is held back by the tracer. A column
/// name that was redacted is not guessed at, and the cells using it are held
/// back.
pub fn params_of_run(doc: &NotebookDoc, recorded: &[RedactedParam]) -> ResolvedParams {
    let mut out = ResolvedParams::default();
    for def in &doc.parameters {
        let Some(param) = recorded
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(&def.name))
        else {
            continue;
        };
        let value = match &param.value {
            Some(value) => params::from_json(def, value).ok(),
            None if param.redacted && !matches!(def.ty, ParamType::Identifier { .. }) => {
                Some(ParamValue::Null)
            }
            None => None,
        };
        if let Some(value) = value {
            out.values.insert(def.name.clone(), value);
        }
    }
    out
}

/// A parameter value as a person reads it.
pub fn param_text(value: &ParamValue) -> String {
    match value {
        ParamValue::Null => String::new(),
        ParamValue::DateRange { start, end } => format!("{start}..{end}"),
        ParamValue::List(items) => items.iter().map(param_text).collect::<Vec<_>>().join(", "),
        other => match other.to_json() {
            serde_json::Value::String(s) => s,
            json => json.to_string(),
        },
    }
}

struct Builder<'a> {
    input: &'a BuildInput<'a>,
    tracer: Tracer<'a>,
    /// Text of sensitive parameters, taken out wherever it turns up.
    sensitive: Vec<String>,
    held: Vec<Held>,
}

/// Build the report. Pure: the same input gives the same report.
pub fn build(input: &BuildInput<'_>) -> Result<Published, BuildError> {
    input.spec.check()?;
    if input.run_doc_hash != doc_hash(input.doc) {
        return Err(BuildError::NotebookChanged);
    }
    if let Some(cell) = input.spec.hiding_rows(input.doc) {
        return Err(BuildError::HidesRows(cell.relation_name().to_string()));
    }
    let sensitive = input
        .doc
        .parameters
        .iter()
        .filter(|def| def.is_redacted())
        .filter_map(|def| input.params.get(&def.name))
        .map(param_text)
        .filter(|text| text.chars().count() >= 3)
        .collect();
    let mut masks = asked_masks(input.doc);
    masks.extend(input.masks.iter().cloned());
    let mut builder = Builder {
        input,
        tracer: Tracer {
            doc: input.doc,
            outputs: input.outputs,
            dialects: input.dialects,
            params: input.params,
            rules: input.rules,
            overrides: input.overrides,
            masks: &masks,
            found: RefCell::default(),
        },
        sensitive,
        held: Vec::new(),
    };
    let mut items = Vec::new();
    let mut cells = Vec::new();
    let mut sources = BTreeSet::new();
    for cell in &input.doc.cells {
        let Some(choice) = input.spec.cells.iter().find(|c| c.id == cell.id) else {
            let reason = if shows_part(input.doc, cell) {
                HeldReason::HidesRows
            } else {
                HeldReason::NotListed
            };
            builder.hold(cell, None, reason);
            continue;
        };
        if cell.collapsed {
            builder.hold(cell, None, HeldReason::Collapsed);
            continue;
        }
        let Some((item, entry)) = builder.item(cell, choice) else {
            continue;
        };
        sources.extend(item.source.clone());
        items.push(item);
        cells.push(entry);
    }
    if items.is_empty() {
        return Err(BuildError::Nothing);
    }

    let mut filters: Vec<String> = Vec::new();
    for wanted in &input.spec.filters {
        let shown = items.iter().find_map(|item| match &item.view {
            View::Table(table) => table
                .column_index(wanted)
                .map(|i| table.columns[i].name.clone()),
            _ => None,
        });
        match shown {
            Some(name) if !filters.contains(&name) => filters.push(name),
            Some(_) => {}
            None => builder.held.push(Held {
                cell: None,
                name: Some(wanted.clone()),
                reason: HeldReason::FilterNotShown,
            }),
        }
    }

    let open = input.spec.open_parameters(input.doc);
    for name in &input.spec.parameters {
        if !open.iter().any(|d| d.name.eq_ignore_ascii_case(name)) {
            builder.held.push(Held {
                cell: None,
                name: Some(name.clone()),
                reason: HeldReason::ParameterClosed,
            });
        }
    }
    let parameters: Vec<ShownParameter> = open
        .into_iter()
        .map(|def| ShownParameter {
            name: def.name.clone(),
            label: if def.label.trim().is_empty() {
                def.name.clone()
            } else {
                def.label.clone()
            },
            value: input
                .params
                .get(&def.name)
                .map(|v| builder.clean(&param_text(v)))
                .unwrap_or_default(),
        })
        .collect();

    // The report is as old as its oldest result, and of unknown age when one
    // of them is.
    let as_of = sources
        .iter()
        .map(|id| {
            input
                .outputs
                .get(id)
                .and_then(|o| extracted_at(&o.provenance))
        })
        .collect::<Option<Vec<_>>>()
        .and_then(|times| times.into_iter().min());
    let title = builder.clean(input.spec.title.trim());
    let manifest = Manifest {
        title: title.clone(),
        brand: input.spec.brand.name.clone(),
        as_of,
        cells,
        filters: filters.clone(),
        parameters: parameters.iter().map(|p| p.name.clone()).collect(),
        held: builder.held,
    };
    Ok(Published {
        title,
        layout: input.spec.layout,
        brand: input.spec.brand.clone(),
        items,
        filters,
        parameters,
        as_of,
        manifest,
    })
}

fn extracted_at(provenance: &Provenance) -> Option<DateTime<Utc>> {
    provenance
        .sources
        .iter()
        .filter_map(extracted_at)
        .chain(provenance.extracted_at)
        .min()
}

impl Builder<'_> {
    fn hold(&mut self, cell: &Cell, name: Option<&str>, reason: HeldReason) {
        let held = Held {
            cell: Some(cell.relation_name().to_string()),
            name: name.map(str::to_string),
            reason,
        };
        if !self.held.contains(&held) {
            self.held.push(held);
        }
    }

    /// `text` without passwords, keys and sensitive parameter values.
    fn clean(&self, text: &str) -> String {
        let (mut text, _) = mask_secrets(text);
        for value in &self.sensitive {
            if text.contains(value.as_str()) {
                text = text.replace(value.as_str(), &self.input.report_labels.redacted);
            }
        }
        text
    }

    fn item(&mut self, cell: &Cell, choice: &CellChoice) -> Option<(Item, ManifestCell)> {
        let name = cell.relation_name().to_string();
        let entry = |kind, columns, drawn_from, rows, of| ManifestCell {
            name: name.clone(),
            kind,
            columns,
            drawn_from,
            rows,
            of,
            unsorted: false,
            unpivoted: false,
        };
        if cell.kind == CellKind::Markdown {
            let Some(text) = self.markdown(cell) else {
                self.hold(cell, None, HeldReason::QuotesSql);
                return None;
            };
            if text.trim().is_empty() {
                return None;
            }
            return Some((
                Item {
                    title: String::new(),
                    view: View::Markdown(text),
                    source: None,
                    takeaway: match &choice.takeaway {
                        Takeaway::Text(t) if !t.trim().is_empty() => Some(self.clean(t)),
                        _ => None,
                    },
                    unsorted: false,
                    unpivoted: false,
                },
                entry("text", Vec::new(), Vec::new(), 0, None),
            ));
        }
        let input = self.input;
        let doc = input.doc;
        if !super::spec::can_publish(&cell.kind) {
            self.hold(cell, None, HeldReason::Unsupported);
            return None;
        }
        let output =
            source_of(doc, cell).and_then(|source| Some((source, input.outputs.get(&source.id)?)));
        let Some((source, output)) = output else {
            self.hold(cell, None, HeldReason::NoResult);
            return None;
        };
        let mut output = output.clone();
        if output.completeness.supports_summaries() && self.tracer.reads_part(source) {
            output.completeness = crate::notebook::Completeness::DerivedFromPartial;
        }
        let output = &output;
        let title = self.clean(cell.relation_name());
        let source_id = Some(source.id.clone());
        match cell.kind {
            CellKind::Chart => {
                let Some(mut spec) = chart_spec(cell) else {
                    self.hold(cell, None, HeldReason::Unsupported);
                    return None;
                };
                let used: Vec<String> = spec.columns().into_iter().map(str::to_string).collect();
                let data = self.needed(cell, source, output, choice, &used)?;
                let table = self.table(&data, None);
                spec.title = spec.title.take().map(|t| self.clean(&t));
                spec.subtitle = spec.subtitle.take().map(|t| self.clean(&t));
                for note in &mut spec.annotations {
                    note.text = self.clean(&note.text);
                }
                let takeaway = self.takeaway(choice, || {
                    takeaway::compute(
                        &table,
                        spec.y.first().map(|y| y.column.as_str()),
                        spec.x.as_ref().map(|x| x.column.as_str()),
                        self.input.labels,
                    )
                });
                let title = spec.title.clone().unwrap_or(title);
                Some((
                    Item {
                        title,
                        view: View::Chart(ChartBlock {
                            cell_id: None,
                            spec,
                            data: table,
                            caption: None,
                        }),
                        source: source_id,
                        takeaway,
                        unsorted: false,
                        unpivoted: false,
                    },
                    entry("chart", Vec::new(), used, 0, None),
                ))
            }
            CellKind::Kpi => {
                let used = columns_used(cell, Some(output));
                let data = self.needed(cell, source, output, choice, &used)?;
                let first = output.columns.first().map(|c| c.name.as_str());
                let tiles = self.tiles(cell, choice, &data, first);
                if tiles.is_empty() {
                    self.hold(cell, None, HeldReason::NoResult);
                    return None;
                }
                Some((
                    Item {
                        title,
                        view: View::Kpis(tiles),
                        source: source_id,
                        takeaway: match &choice.takeaway {
                            Takeaway::Text(t) if !t.trim().is_empty() => Some(self.clean(t)),
                            _ => None,
                        },
                        unsorted: false,
                        unpivoted: false,
                    },
                    entry("kpi", Vec::new(), used, 0, None),
                ))
            }
            _ => {
                let keep = self.listed(cell, source, output, choice);
                if keep.is_empty() {
                    self.hold(cell, None, HeldReason::NoResult);
                    return None;
                }
                let data = pick(output, &keep);
                let table = self.table(&data, Some(self.input.spec.max_rows));
                let takeaway = self.takeaway(choice, || {
                    takeaway::compute(&table, None, None, self.input.labels)
                });
                let rows = table.rows.len();
                let of = (table.source_rows() > rows as u64).then(|| table.source_rows());
                let columns = table.columns.iter().map(|c| c.name.clone()).collect();
                let (unsorted, unpivoted) = (reorders_rows(cell), asks_for_pivot(cell));
                let mut entry = entry("table", columns, Vec::new(), rows, of);
                entry.unsorted = unsorted;
                entry.unpivoted = unpivoted;
                Some((
                    Item {
                        title,
                        view: View::Table(table),
                        source: source_id,
                        takeaway,
                        unsorted,
                        unpivoted,
                    },
                    entry,
                ))
            }
        }
    }

    fn takeaway(&self, choice: &CellChoice, auto: impl FnOnce() -> String) -> Option<String> {
        match &choice.takeaway {
            Takeaway::Auto => Some(auto()),
            Takeaway::Off => None,
            Takeaway::Text(text) => (!text.trim().is_empty()).then(|| self.clean(text)),
        }
    }

    /// The columns of `output` that `cell` may show, reporting the others.
    fn listed(
        &mut self,
        cell: &Cell,
        source: &Cell,
        output: &CellOutput,
        choice: &CellChoice,
    ) -> Vec<usize> {
        let held = self.tracer.held(source);
        let mut keep = Vec::new();
        for (i, column) in output.columns.iter().enumerate() {
            let listed = choice
                .columns
                .iter()
                .any(|c| c.eq_ignore_ascii_case(&column.name));
            match held.get(i).copied().unwrap_or(Some(HeldReason::Untraced)) {
                Some(reason) => self.hold(cell, Some(&column.name), reason),
                None if !listed => self.hold(cell, Some(&column.name), HeldReason::NotListed),
                None => keep.push(i),
            }
        }
        for wanted in &choice.columns {
            if output.column_index(wanted).is_none() {
                self.hold(cell, Some(wanted), HeldReason::Gone);
            }
        }
        keep
    }

    /// `output` with only the columns in `used`, or `None` (reported) when one
    /// of them may not be shown.
    fn needed(
        &mut self,
        cell: &Cell,
        source: &Cell,
        output: &CellOutput,
        choice: &CellChoice,
        used: &[String],
    ) -> Option<CellOutput> {
        let held = self.tracer.held(source);
        let mut keep = Vec::new();
        for name in used {
            let Some(i) = output.column_index(name) else {
                self.hold(cell, Some(name), HeldReason::Gone);
                return None;
            };
            let listed = choice.columns.iter().any(|c| c.eq_ignore_ascii_case(name));
            // Every column of that name, since a chart goes by the name.
            let blocked = output.columns.iter().enumerate().any(|(n, c)| {
                c.name.eq_ignore_ascii_case(name)
                    && held
                        .get(n)
                        .copied()
                        .unwrap_or(Some(HeldReason::Untraced))
                        .is_some()
            });
            if blocked || !listed {
                self.hold(cell, Some(name), HeldReason::NeedsHeld);
                return None;
            }
            if !keep.contains(&i) {
                keep.push(i);
            }
        }
        Some(pick(output, &keep))
    }

    /// `output` as a table of at most `cap` rows, its text cleaned.
    fn table(&self, output: &CellOutput, cap: Option<usize>) -> TableBlock {
        let cap = cap.unwrap_or(usize::MAX);
        let rows = output
            .rows
            .iter()
            .take(cap)
            .map(|row| {
                row.iter()
                    .map(|value| match value {
                        CellValue::String(text) => CellValue::String(self.clean(text)),
                        other => other.clone(),
                    })
                    .collect()
            })
            .collect();
        let columns = output
            .columns
            .iter()
            .map(|c: &ResultColumn| TableColumn::new(c.name.clone(), c.data_type.clone()))
            .collect();
        let mut table = TableBlock::new(columns, rows);
        table.completeness = output.completeness.into();
        if output.rows.len() > cap && table.completeness.is_complete() {
            table.completeness = Completeness::Truncated { cap: cap as u64 };
        }
        table.total_rows = Some(output.row_count);
        table
    }

    /// `first` is the first column of the input, which a KPI that names none
    /// reads. In `data` another column may be the first.
    fn tiles(
        &mut self,
        cell: &Cell,
        choice: &CellChoice,
        data: &CellOutput,
        first: Option<&str>,
    ) -> Vec<Tile> {
        let Ok(mut spec) = KpiCellSpec::parse(&cell.spec) else {
            return Vec::new();
        };
        for tile in &mut spec.tiles {
            if let ValueSource::Cell { column, .. } = &mut tile.kpi.value
                && column.is_none()
            {
                *column = first.map(str::to_string);
            }
        }
        let input = self.input;
        let doc = input.doc;
        // Another run's rows went through no check here, so a comparison with
        // the previous run is left out.
        let baseline = spec
            .baseline
            .as_deref()
            .filter(|_| spec.uses_baseline() && !spec.baseline_is_previous_run())
            .and_then(|token| doc.cell(token).or_else(|| doc.resolve(token)))
            .and_then(|other| {
                let output = input.outputs.get(&other.id)?;
                self.needed(
                    cell,
                    other,
                    output,
                    choice,
                    &columns_used(cell, Some(output)),
                )
            });
        let baseline = baseline.as_ref().map(output_view);
        let labels = self.input.report_labels;
        let view = output_view(data);
        evaluate(&spec, &view, baseline.as_ref())
            .into_iter()
            .zip(&spec.tiles)
            .filter_map(|(outcome, tile)| {
                let Ok(result) = outcome.result else {
                    let label = Some(tile.label.trim()).filter(|l| !l.is_empty());
                    self.hold(cell, label, HeldReason::NoResult);
                    return None;
                };
                let compared = match &tile.kpi.comparison {
                    Some(Comparison::Target { .. }) => labels.kpi_target.clone(),
                    Some(Comparison::Baseline) => labels.kpi_baseline.clone(),
                    _ => result
                        .comparison_period
                        .clone()
                        .unwrap_or_else(|| labels.kpi_previous.clone()),
                };
                let mut block = kpi_block(tile, &result, &compared, None);
                if block.label.trim().is_empty() {
                    block.label = cell.relation_name().to_string();
                }
                block.label = self.clean(&block.label);
                let caption = block.caption.take().map(|c| self.clean(&c));
                // Also where the author said a total of part of the rows will do.
                let part = result.inconclusive || !data.completeness.supports_summaries();
                let warning = part.then(|| labels.kpi_incomplete.clone());
                let caption: Vec<String> = warning.into_iter().chain(caption).collect();
                block.caption = (!caption.is_empty()).then(|| caption.join(" "));
                block.value = block.value.filter(|v| v.is_finite());
                let live = live_value(&tile.kpi.value)
                    .filter(|_| {
                        matches!(tile.kpi.comparison, None | Some(Comparison::Target { .. }))
                    })
                    .filter(|_| block.format.style != NumberStyle::Compact);
                Some(Tile { block, live })
            })
            .collect()
    }

    /// Markdown with its parameters filled in, without quoted queries.
    /// `None` when a query is quoted in a way that cannot be cut out.
    fn markdown(&mut self, cell: &Cell) -> Option<String> {
        let source = cell.source.as_str();
        let open = self.input.spec.open_parameters(self.input.doc);
        let mut text = String::with_capacity(source.len());
        let mut last = 0;
        for r in find_references(
            source,
            SourceLanguage::Markdown,
            self.input.dialects.default,
        ) {
            text.push_str(&source[last..r.start]);
            // A value from another cell went through no check, and a parameter
            // the author did not list stays here like a column would.
            let shown = match &r.target {
                RefTarget::Param { name, .. } => {
                    let listed = open.iter().any(|d| d.name.eq_ignore_ascii_case(name));
                    if !listed {
                        self.hold(cell, Some(name), HeldReason::NotListed);
                    }
                    self.input.params.get(name).filter(|_| listed)
                }
                _ => None,
            };
            match shown {
                Some(value) => text.push_str(&param_text(value)),
                None => text.push('…'),
            }
            last = r.end;
        }
        text.push_str(&source[last..]);
        let text = without_sql_fences(&text);
        (!quotes_sql(&markdown::parse(&text).blocks)).then(|| self.clean(&text))
    }
}

fn live_value(source: &ValueSource) -> Option<LiveValue> {
    match source {
        ValueSource::RowCount => Some(LiveValue {
            column: None,
            aggregate: "count",
        }),
        ValueSource::Aggregate { column, aggregate } => {
            let aggregate = match aggregate {
                Aggregate::Sum => "sum",
                Aggregate::Avg => "avg",
                Aggregate::Min => "min",
                Aggregate::Max => "max",
                Aggregate::Count => "count",
                Aggregate::CountNonNull => "count_non_null",
                _ => return None,
            };
            Some(LiveValue {
                column: Some(column.clone()),
                aggregate,
            })
        }
        ValueSource::Cell { .. } => None,
    }
}

fn pick(output: &CellOutput, keep: &[usize]) -> CellOutput {
    let mut out = output.clone();
    out.columns = keep.iter().map(|&i| output.columns[i].clone()).collect();
    out.rows = Arc::new(
        output
            .rows
            .iter()
            .map(|row| {
                keep.iter()
                    .map(|&i| row.get(i).cloned().unwrap_or(CellValue::Null))
                    .collect()
            })
            .collect(),
    );
    out
}

fn looks_like_sql(text: &str) -> bool {
    let mut words = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with("--"))
        .flat_map(str::split_whitespace);
    let first = words
        .next()
        .unwrap_or_default()
        .trim_start_matches('(')
        .to_ascii_lowercase();
    words.next().is_some()
        && matches!(
            first.as_str(),
            "select"
                | "with"
                | "insert"
                | "update"
                | "delete"
                | "merge"
                | "exec"
                | "execute"
                | "create"
                | "alter"
                | "drop"
                | "truncate"
                | "declare"
                | "use"
                | "grant"
        )
}

fn is_sql_language(info: &str) -> bool {
    let word = info
        .split(|c: char| !c.is_ascii_alphanumeric())
        .find(|w| !w.is_empty())
        .unwrap_or_default()
        .to_ascii_lowercase();
    word.contains("sql") || matches!(word.as_str(), "kql" | "kusto" | "cypher" | "dax" | "mdx")
}

/// Whether code within a line of text holds a query.
fn inline_sql(content: &[Inline]) -> bool {
    content.iter().any(|part| match part {
        Inline::Code(text) => looks_like_sql(text),
        Inline::Strong(inner)
        | Inline::Emphasis(inner)
        | Inline::Strike(inner)
        | Inline::Link { content: inner, .. } => inline_sql(inner),
        Inline::Text(_) | Inline::Image { .. } | Inline::Break => false,
    })
}

/// Whether code anywhere in `blocks` holds a query.
fn quotes_sql(blocks: &[MdBlock]) -> bool {
    blocks.iter().any(|block| match block {
        MdBlock::Paragraph(content) | MdBlock::Heading { content, .. } => inline_sql(content),
        MdBlock::Table { header, rows, .. } => header
            .iter()
            .chain(rows.iter().flatten())
            .any(|c| inline_sql(c)),
        MdBlock::Code { language, text } => {
            language.as_deref().is_some_and(is_sql_language) || looks_like_sql(text)
        }
        MdBlock::Quote(inner) => quotes_sql(inner),
        MdBlock::List { items, .. } => items.iter().any(|i| quotes_sql(&i.blocks)),
        MdBlock::Rule => false,
    })
}

/// `text` without its top-level fenced code blocks that hold a query.
fn without_sql_fences(text: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    // Where the open fence starts in `out`, its marker, and if it is SQL.
    let mut open: Option<(usize, String, bool)> = None;
    for line in text.lines() {
        let trimmed = line.trim_start();
        let marker: String = trimmed
            .chars()
            .take_while(|c| *c == '`' || *c == '~')
            .collect();
        out.push(line);
        match &open {
            None if marker.len() >= 3 => {
                let sql = is_sql_language(&trimmed[marker.len()..]);
                open = Some((out.len() - 1, marker, sql));
            }
            Some((start, opened, sql))
                if marker.starts_with(opened.as_str())
                    && trimmed[marker.len()..].trim().is_empty() =>
            {
                let body = out[start + 1..out.len() - 1].join("\n");
                if *sql || looks_like_sql(&body) {
                    out.truncate(*start);
                }
                open = None;
            }
            _ => {}
        }
    }
    out.join("\n")
}
