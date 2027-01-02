//! Which values of a notebook's outputs are masked, and the copies of the
//! outputs that may be shown.
//!
//! The output registry keeps every value: cells compute from them, and SQL
//! and local data bind them. Whatever is drawn, listed, searched or exported
//! reads [`NotebookView::shown_output`] instead, in which the non-null values
//! of a masked column are [`HIDDEN_VALUE`]. A SQL cell's columns are masked
//! as its grid masks them. From there the masks follow the data through the
//! cells that read it, whatever name they give a column; a column that can't
//! be followed is masked.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::sync::Arc;

use gpui::{App, Context};
use serde_json::Value;
use sqlly_core::{
    CellValue, DatabaseType, DisplayMessage, MaskRule, MaskingOverrides, ResultColumn, RuleScope,
};
use sqlly_services::analytics::assertions::{Assertion, AssertionOutcome, Metric};
use sqlly_services::analytics::diff::OutputDiff;
use sqlly_services::analytics::kpi::{ColumnRead, Comparison};
use sqlly_services::analytics::profile::ResultProfile;
use sqlly_services::masking::{
    columns_for_people_from, identifiers, mask_error_values_for_people, same_name,
    table_column_is_masked,
};
use sqlly_services::notebook::cells::assertion::{AssertionCellSpec, FailingSample};
use sqlly_services::notebook::cells::diff::{DiffCellSpec, DiffSide, SideSource};
use sqlly_services::notebook::cells::entity_detail::{EntityDetailSpec, EntitySource};
use sqlly_services::notebook::cells::kpi::{KpiCellSpec, PREVIOUS_RUN};
use sqlly_services::notebook::cells::profile::{ProfileCellSpec, WholeTable};
use sqlly_services::notebook::cells::spec::{self, CrossFilter};
use sqlly_services::notebook::cells::table::TableCellSpec;
use sqlly_services::notebook::cells::transform::{TransformCellSpec, TransformStep};
use sqlly_services::notebook::params::ParamType;
use sqlly_services::notebook::references::{Dialects, RefTarget, cell_references};
use sqlly_services::notebook::run_details::{DETAILS_KEY, RunDetails};
use sqlly_services::notebook::{
    Cell, CellKind, CellOutput, Fingerprint, NotebookDoc, Origin, Provenance, RunRecord,
};

use super::doc_adapter::ShellDoc;
use super::history::{compared_key, read_key};
use super::origins::Started;
use super::view::NotebookView;
use super::visual::kpi::spec_with_default_tile;
use super::visual::transform::{columns_before, compile_named};
use crate::connection::ConnectionStore;
use crate::masking_rules::{MaskingRules, should_mask_column_of, should_mask_field};
use crate::preferences::{
    MaskingRulesFile as _, masking_rules_revision, result_formatting_revision,
};
pub(crate) use crate::result_set_difference::HIDDEN_VALUE;
use crate::results::ResultsView;

/// What is masked of one cell's output.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct CellMask {
    names: Vec<String>,
    flags: Vec<bool>,
    /// A KPI or a scalar made from a masked column.
    value: bool,
    /// Only the rows whose first cell is one of these are masked (a profile
    /// has a row per column of its input); every row when empty.
    rows: Vec<String>,
    /// Columns named after values of a masked column (a pivot's).
    renamed: Vec<String>,
}

impl CellMask {
    /// Everything of an output with the columns `names`.
    fn all(names: Vec<String>) -> Self {
        Self {
            flags: vec![true; names.len()],
            names,
            value: true,
            ..Self::default()
        }
    }

    /// What this masks, and what `other`, of the same output, does.
    fn joined(mut self, other: &Self) -> Self {
        if !other.any() {
            return self;
        }
        if self.names.is_empty() {
            let value = self.value || other.value;
            return Self {
                value,
                ..other.clone()
            };
        }
        if !self.any() {
            self.rows.clone_from(&other.rows);
        } else if self.rows != other.rows {
            self.rows.clear();
        }
        for (flag, other) in self.flags.iter_mut().zip(other.flags_of(&self.names)) {
            *flag |= other;
        }
        self.value |= other.value;
        self.renamed.extend(other.renamed.iter().cloned());
        self
    }

    /// This and `other`, of two outputs of one cell that were both read.
    fn beside(mut self, other: &Self) -> Self {
        if !self.rows.is_empty() && !other.rows.is_empty() {
            self.rows.extend(other.rows.iter().cloned());
        } else {
            self.rows.clear();
        }
        self.names.extend(other.names.iter().cloned());
        self.flags.extend(&other.flags);
        self.value |= other.value;
        self.renamed.extend(other.renamed.iter().cloned());
        self
    }

    fn flags_of(&self, names: &[String]) -> Vec<bool> {
        if *names == self.names {
            return self.flags.clone();
        }
        names.iter().map(|name| self.hides(name)).collect()
    }

    pub(crate) fn any(&self) -> bool {
        self.value || self.flags.contains(&true)
    }

    /// Whether `column` is masked. One that the output does not have may be
    /// a masked one under an older name.
    pub(crate) fn hides(&self, column: &str) -> bool {
        let mut known = false;
        for (name, hidden) in self.names.iter().zip(&self.flags) {
            if same_name(name, column) {
                if *hidden {
                    return true;
                }
                known = true;
            }
        }
        !known && self.any()
    }

    pub(crate) fn flags_for(&self, columns: &[ResultColumn]) -> Vec<bool> {
        let names: Vec<String> = columns.iter().map(|c| c.name.clone()).collect();
        self.flags_of(&names)
    }

    fn hidden_names(&self) -> impl Iterator<Item = &String> {
        let flagged = self.names.iter().zip(&self.flags);
        flagged.filter(|(_, hidden)| **hidden).map(|(name, _)| name)
    }

    fn hides_read(&self, read: &ColumnRead) -> bool {
        match read {
            ColumnRead::First => self.flags.first().copied().unwrap_or_else(|| self.any()),
            ColumnRead::Named(name) => self.hides(name),
        }
    }

    /// `output` as it may be shown.
    fn apply(&self, output: &CellOutput) -> CellOutput {
        let mut shown = output.clone();
        shown.rows = Arc::new(hidden_rows(
            &output.rows,
            &self.flags_for(&output.columns),
            &self.rows,
        ));
        // It names columns, some of them after masked values.
        forget_origin(&mut shown.provenance);
        let mut renamed = 0;
        for column in &mut shown.columns {
            if self.renamed.contains(&column.name) {
                renamed += 1;
                column.name = if renamed == 1 {
                    HIDDEN_VALUE.to_string()
                } else {
                    format!("{HIDDEN_VALUE} {renamed}")
                };
            }
        }
        shown
    }
}

fn forget_origin(provenance: &mut Provenance) {
    provenance.origin = None;
    provenance.sources.iter_mut().for_each(forget_origin);
}

fn hidden_rows(rows: &[Vec<CellValue>], flags: &[bool], only: &[String]) -> Vec<Vec<CellValue>> {
    let covered = |row: &[CellValue]| {
        only.is_empty()
            || matches!(row.first(), Some(CellValue::String(name))
                if only.iter().any(|hidden| same_name(hidden, name)))
    };
    rows.iter()
        .map(|row| {
            if !covered(row) {
                return row.clone();
            }
            row.iter()
                .enumerate()
                .map(|(at, cell)| {
                    // A cell past the known columns is not known to be harmless.
                    let hidden = flags.get(at).copied().unwrap_or(true);
                    if hidden && !matches!(cell, CellValue::Null) {
                        CellValue::String(HIDDEN_VALUE.into())
                    } else {
                        cell.clone()
                    }
                })
                .collect()
        })
        .collect()
}

/// `rows` with the values of the flagged columns hidden.
pub(crate) fn hide_columns(rows: &[Vec<CellValue>], flags: &[bool]) -> Vec<Vec<CellValue>> {
    if flags.contains(&true) {
        hidden_rows(rows, flags, &[])
    } else {
        rows.to_vec()
    }
}

/// The masks of every cell that has any.
#[derive(Debug, Default)]
pub(crate) struct Masks {
    cells: HashMap<String, Arc<CellMask>>,
    /// Cells of a saved run whose output was kept, `None` for the outputs
    /// of the open notebook.
    saved: Option<HashSet<String>>,
    /// Those of them that are hidden, or partly, because nothing says what
    /// they were made from.
    pub(crate) unknown: BTreeSet<String>,
    /// Columns that a cell's grid on screen does not mask yet, by cell.
    for_grids: Vec<(String, Vec<String>)>,
    /// The run whose output each mask is of.
    runs: HashMap<String, String>,
    /// Changes with the masks.
    pub(crate) hash: u64,
}

impl Masks {
    pub(crate) fn get(&self, cell: &str) -> Option<&Arc<CellMask>> {
        self.cells.get(cell)
    }

    pub(crate) fn any(&self, cell: &str) -> bool {
        self.get(cell).is_some_and(|mask| mask.any())
    }

    pub(crate) fn hides(&self, cell: &str, column: &str) -> bool {
        self.get(cell).is_some_and(|mask| mask.hides(column))
    }

    /// Whether the KPI or scalar that `cell` shows is made from a masked column.
    pub(crate) fn hides_value(&self, cell: &str) -> bool {
        self.get(cell).is_some_and(|mask| mask.value)
    }

    fn flags_for(&self, cell: &str, columns: &[ResultColumn]) -> Vec<bool> {
        match self.get(cell) {
            Some(mask) => mask.flags_for(columns),
            None => vec![false; columns.len()],
        }
    }

    pub(crate) fn shown(&self, cell: &str, output: &CellOutput) -> Option<CellOutput> {
        self.get(cell)
            .filter(|mask| mask.any())
            .map(|mask| mask.apply(output))
    }
}

/// What is masked of the outputs that an analysis cell read, where that is
/// not what its cells show now.
#[derive(Default)]
pub(crate) struct ReadMasks {
    /// Of the outputs that their cells have replaced since, by cell.
    replaced: HashMap<String, Replaced>,
    /// Of the earlier output that its checks compare with.
    baseline: Option<Arc<CellMask>>,
}

struct Replaced {
    mask: Option<Arc<CellMask>>,
    connection: Option<uuid::Uuid>,
    engine: Option<DatabaseType>,
}

impl Replaced {
    /// What is masked of each of `inputs`, by cell.
    fn all<'a>(
        inputs: impl IntoIterator<Item = &'a Origin>,
        by_hand: &ByHand,
    ) -> HashMap<String, Self> {
        let of = |input: &Origin| {
            let read = Self {
                mask: mask_of(input, by_hand),
                connection: input.connection_id,
                engine: input.naming_engine(),
            };
            (input.cell_id.clone(), read)
        };
        inputs.into_iter().map(of).collect()
    }
}

impl ReadMasks {
    fn of(&self, cell: &str) -> Option<&Arc<CellMask>> {
        self.replaced.get(cell)?.mask.as_ref()
    }

    fn any(&self) -> bool {
        let mut masks = self.replaced.values().filter_map(|r| r.mask.as_ref());
        masks.any(|mask| mask.any()) || self.baseline.as_ref().is_some_and(|mask| mask.any())
    }
}

/// The version of an output, the masks it was given, and the masked copy.
type MaskedCopy = (u64, u64, Arc<CellOutput>);

/// The masks as last worked out, kept with the outputs.
#[derive(Default)]
pub(crate) struct MaskCache {
    current: RefCell<Option<(u64, Rc<Masks>)>>,
    /// What the rules say of one result, by what they were asked.
    ruled: RefCell<HashMap<String, (u64, Vec<bool>)>>,
    /// Masked copies, by the output's version and the masks.
    shown: RefCell<HashMap<String, MaskedCopy>>,
    /// Each cell as it was when it made its output, by that output's run: an
    /// edit since says nothing about the values that are still there.
    ran: RefCell<HashMap<String, (String, Arc<Cell>)>>,
    /// Each cell as its latest run found it.
    started: RefCell<HashMap<String, Rc<Started>>>,
    /// [`ReadMasks`] of the analysis cells, by what they follow from.
    read: RefCell<HashMap<String, (u64, Rc<ReadMasks>)>>,
    /// The masks that the document was told of.
    told: u64,
    /// The masks that the grids were told of: cell, output version, column.
    told_grids: HashSet<(String, u64, String)>,
}

impl MaskCache {
    /// The masks of the last frame or run, for what has no `App` at hand.
    pub(crate) fn last(&self) -> Rc<Masks> {
        let current = self.current.borrow();
        current.as_ref().map(|(_, m)| m.clone()).unwrap_or_default()
    }

    /// The latest run of `cell`.
    pub(super) fn started(&self, cell: &str) -> Option<Rc<Started>> {
        self.started.borrow().get(cell).cloned()
    }

    /// `cell` as run `run_id` found it, when that is its latest.
    fn as_started(&self, cell: &str, run_id: &str) -> Option<Arc<Cell>> {
        let started = self.started(cell)?;
        (started.run_id == run_id).then(|| started.cell.clone())
    }

    /// `cell` as it was when it made the output of `run_id`.
    fn as_run(&self, cell: &Cell, run_id: &str) -> Arc<Cell> {
        let mut ran = self.ran.borrow_mut();
        match ran.get(&cell.id) {
            Some((run, known)) if run == run_id => known.clone(),
            _ => {
                let known = self
                    .as_started(&cell.id, run_id)
                    .unwrap_or_else(|| Arc::new(cell.clone()));
                ran.insert(cell.id.clone(), (run_id.to_string(), known.clone()));
                known
            }
        }
    }
}

fn hash_of(value: impl Hash) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    value.hash(&mut h);
    h.finish()
}

/// Cells whose columns have names of their own, which the rules can match.
/// The others show another cell's columns or figures about them; a table
/// cell's grid can mask more of them.
fn has_own_columns(cell: &Cell) -> bool {
    !matches!(
        cell.kind,
        CellKind::Chart
            | CellKind::Pivot
            | CellKind::Kpi
            | CellKind::Scalar
            | CellKind::Profile
            | CellKind::Plan
            | CellKind::Assertion
            | CellKind::Diff
            | CellKind::Markdown
    )
}

/// The masks of the connections a result came from; those of every
/// connection when it is not known.
fn overrides_of(provenance: Option<&Provenance>) -> MaskingOverrides {
    overrides_on(provenance.and_then(|p| p.connection_id))
}

/// As [`overrides_of`], of connection `id`.
fn overrides_on(id: Option<uuid::Uuid>) -> MaskingOverrides {
    let store = ConnectionStore::global();
    id.and_then(|id| store.last_masking(id))
        .unwrap_or_else(|| store.masking_of_any())
}

/// What the columns of a cell are judged by besides their names.
#[derive(Clone, Copy, Debug, Default)]
struct Asked<'a> {
    /// The cell's text or its directives.
    sql: &'a str,
    /// `sql` is the statement that made the result.
    ran: bool,
    /// For a cell with a statement of its own: the engine that ran it, and
    /// the statement when it is known.
    statement: Option<(Option<DatabaseType>, Option<&'a str>)>,
}

/// Which of `columns` the rules, the connection's masks, the formats chosen
/// in Settings and `asked`'s own directives mask. `engine` is the one that
/// named the columns.
fn ruled(
    engine: Option<DatabaseType>,
    columns: &[ResultColumn],
    asked: Asked<'_>,
    overrides: &MaskingOverrides,
) -> Vec<bool> {
    let Asked {
        sql,
        ran,
        statement,
    } = asked;
    let mut profile = ConnectionStore::create_sql_login("", "", 0, None, "", "", false, false);
    profile.masking = overrides.clone();
    // Without the statement that ran there is only the cell's own text, in
    // which parameters have no value.
    let hides_whole = if ran {
        sqlly_services::masking::hides_whole_result
    } else {
        sqlly_services::masking::hides_saved_result
    };
    if let Some((ran_on, statement)) = statement
        && hides_whole(ran_on, &MaskingRules::load(), overrides, statement)
    {
        return vec![true; columns.len()];
    }
    let masked = crate::tool_dialog::masked_in_results_from(engine, columns, sql, &profile);
    let mut flags: Vec<bool> = (0..columns.len()).map(|at| masked.contains(&at)).collect();
    if !ran {
        let rules = MaskingRules::load();
        for (flag, column) in flags.iter_mut().zip(columns) {
            *flag |= should_mask_column_of(engine, &rules, overrides, &column.name, None, None);
        }
    }
    flags
}

/// Which of `columns`, the result of `sql`, come from a column named in
/// `hidden`, or may.
fn traced(
    engine: Option<DatabaseType>,
    sql: &str,
    hidden: &[String],
    columns: &[String],
) -> Vec<bool> {
    if hidden.is_empty() {
        return vec![false; columns.len()];
    }
    let rules = MaskingRules {
        enabled: true,
        patterns: Vec::new(),
    };
    let overrides = MaskingOverrides {
        include: hidden
            .iter()
            .map(|name| MaskRule {
                pattern: name.clone(),
                scope: RuleScope::ColumnName,
            })
            .collect(),
        exclude: Vec::new(),
    };
    let flags = columns_for_people_from(engine, &rules, &overrides, sql, columns).hidden;
    if flags.len() == columns.len() {
        flags
    } else {
        vec![true; columns.len()]
    }
}

/// What a cell's own columns are masked by before its inputs are looked at.
#[derive(Default)]
struct Own {
    columns: Vec<ResultColumn>,
    flags: Vec<bool>,
    /// The result in the cell's grid and what the grid masks of it.
    grid: Option<(Vec<String>, Vec<bool>)>,
}

type OutputOf<'a> = &'a dyn Fn(&str) -> Option<Arc<CellOutput>>;

/// The cells that a [`Pass`] is about.
#[derive(Clone, Copy)]
enum Cells<'a> {
    /// The open notebook's.
    Open(&'a ShellDoc),
    /// An older output's cell and what it read.
    Made(&'a NotebookDoc, &'a Origin),
}

/// Engines whose `{{references}}` are looked for when the engine that ran a
/// query is not known: what is a comment or a string differs.
const ANY_ENGINE: [DatabaseType; 5] = [
    DatabaseType::Postgres,
    DatabaseType::MySql,
    DatabaseType::SqlServer,
    DatabaseType::DuckDb,
    DatabaseType::Snowflake,
];

/// One pass over the notebook's cells, each after those it reads.
struct Pass<'a> {
    of: Cells<'a>,
    output: OutputOf<'a>,
    /// The cells as they were when they made their outputs.
    cells: HashMap<String, Arc<Cell>>,
    own: HashMap<String, Own>,
    /// The masks before, for a cell whose input is gone.
    before: Rc<Masks>,
    done: HashMap<String, Option<Arc<CellMask>>>,
    /// Cells whose masks are being worked out.
    busy: HashSet<String>,
    /// Masks of outputs made from an older output of a cell than it has now.
    moved: HashMap<String, Arc<CellMask>>,
    saved: Option<HashSet<String>>,
    for_grids: Vec<(String, Vec<String>)>,
}

impl Pass<'_> {
    fn model(&self) -> &NotebookDoc {
        match self.of {
            Cells::Open(doc) => doc.model(),
            Cells::Made(model, _) => model,
        }
    }

    /// The cell that `token` in a cell's settings names.
    fn resolve(&self, token: &str) -> Option<String> {
        let cells = &self.model().cells;
        let named = |cell: &&Cell| {
            let name = cell.name.as_deref();
            name.is_some_and(|name| name.eq_ignore_ascii_case(token))
        };
        let cell = cells.iter().find(|cell| cell.id == token);
        let cell = cell.or_else(|| cells.iter().find(named))?;
        (!token.is_empty()).then(|| cell.id.clone())
    }

    fn mask(&mut self, id: &str) -> Option<Arc<CellMask>> {
        if let Some(mask) = self.done.get(id) {
            return mask.clone();
        }
        // Cells that read each other never run, but one can seem to when an
        // engine that did not run it would read it differently.
        if !self.busy.insert(id.to_string()) {
            let names = self.columns(id).into_iter().map(|c| c.name);
            return Some(Arc::new(CellMask::all(names.collect())));
        }
        let cell = self.cells.get(id).cloned();
        let mask = cell.and_then(|cell| {
            let mask = self.work_out(&cell);
            if self.lost_input(&cell) {
                self.or_before(&cell.id, mask)
            } else {
                mask
            }
        });
        let mask = match self.moved.get(id) {
            Some(moved) => Some(mask.unwrap_or_default().joined(moved)),
            None => mask,
        };
        let mask = mask.filter(CellMask::any).map(Arc::new);
        self.busy.remove(id);
        self.done.insert(id.to_string(), mask.clone());
        mask
    }

    /// The ways to read the SQL of `cell`: as the connection it has now does,
    /// and as the engine that made its output did, when that is another one.
    /// With each, whether it may read the notebook's local data. `None` is an
    /// engine that is not known.
    fn readings(&self, cell: &Cell) -> Vec<(Option<DatabaseType>, Dialects, bool)> {
        let doc = match self.of {
            Cells::Open(doc) => doc,
            Cells::Made(_, origin) => {
                return match origin.engine {
                    Some(ran) => vec![(Some(ran), Dialects::single(ran), false)],
                    None => ANY_ENGINE
                        .map(|engine| (None, Dialects::single(engine), false))
                        .to_vec(),
                };
            }
        };
        let local = doc.targets_local(&cell.id);
        let now = if local {
            DatabaseType::DuckDb
        } else {
            doc.database_type_for(&cell.id)
        };
        let mut all = vec![(Some(now), doc.dialects(), local)];
        let ran = (self.output)(&cell.id).and_then(|output| output.provenance.engine);
        if let Some(ran) = ran.filter(|ran| *ran != now) {
            let local = ran == DatabaseType::DuckDb;
            all.push((Some(ran), Dialects::single(ran), local));
        }
        all
    }

    /// The cells that SQL cell `cell` reads.
    fn reads(&self, cell: &Cell, dialects: &Dialects, local: bool) -> BTreeSet<String> {
        match self.of {
            Cells::Open(doc) => cells_read(doc, cell, dialects, local),
            Cells::Made(_, origin) => origin.inputs.iter().map(|i| i.cell_id.clone()).collect(),
        }
    }

    /// Whether a cell that `cell` read is no longer in the notebook, so that
    /// nothing tells any more what its values came from.
    fn lost_input(&self, cell: &Cell) -> bool {
        let gone = |token: &str| self.resolve(token).is_none();
        cell.spec_inputs()
            .iter()
            .any(|input| input != PREVIOUS_RUN && gone(input))
            || (cell.kind == CellKind::Sql
                && self.readings(cell).iter().any(|(_, dialects, _)| {
                    cell_references(self.model(), cell, dialects)
                        .iter()
                        .any(|r| matches!(&r.target, RefTarget::Cell(token) if gone(token)))
                }))
    }

    fn or_before(&self, id: &str, mask: Option<CellMask>) -> Option<CellMask> {
        let run = (self.output)(id).map(|output| output.run_id.clone());
        let known = self.before.get(id);
        let Some(before) = known.filter(|_| self.before.runs.get(id) == run.as_ref()) else {
            return mask;
        };
        match mask {
            Some(mask) if mask.names != before.names && !mask.names.is_empty() => Some(mask),
            mask => Some(mask.unwrap_or_default().joined(before)),
        }
    }

    fn columns(&self, id: &str) -> Vec<ResultColumn> {
        match self.own.get(id) {
            Some(own) => own.columns.clone(),
            None => (self.output)(id)
                .map(|o| o.columns.clone())
                .unwrap_or_default(),
        }
    }

    fn work_out(&mut self, cell: &Cell) -> Option<CellMask> {
        let id = cell.id.as_str();
        let columns = self.columns(id);
        let names: Vec<String> = columns.iter().map(|c| c.name.clone()).collect();
        match &cell.kind {
            CellKind::Chart | CellKind::Table | CellKind::Pivot => {
                let own = self.own_flags(id, names.len());
                let input = cell
                    .spec
                    .get("input")
                    .and_then(Value::as_str)
                    .and_then(|input| self.resolve(input))
                    .and_then(|input| self.mask(&input));
                let hides = |name: &str| input.as_ref().is_some_and(|mask| mask.hides(name));
                let by_row = !own.contains(&true);
                Some(CellMask {
                    flags: names
                        .iter()
                        .zip(own)
                        .map(|(name, own)| own || hides(name))
                        .collect(),
                    names,
                    rows: input
                        .as_ref()
                        .filter(|_| by_row)
                        .map(|mask| mask.rows.clone())
                        .unwrap_or_default(),
                    renamed: input
                        .as_ref()
                        .map(|mask| mask.renamed.clone())
                        .unwrap_or_default(),
                    ..CellMask::default()
                })
            }
            CellKind::Kpi => self.kpi_is_masked(cell).then(|| CellMask {
                flags: names.iter().map(|name| name != "kpi").collect(),
                names,
                value: true,
                ..CellMask::default()
            }),
            CellKind::Scalar => self.scalar_is_masked(cell).then(|| CellMask {
                flags: vec![true; names.len()],
                names,
                value: true,
                ..CellMask::default()
            }),
            CellKind::Profile => {
                let spec = ProfileCellSpec::from_spec(&cell.spec);
                let input = self.mask(&self.resolve(&spec.input)?)?;
                Some(CellMask {
                    flags: names
                        .iter()
                        .map(|name| matches!(name.as_str(), "min" | "max" | "mean"))
                        .collect(),
                    names,
                    rows: input.hidden_names().cloned().collect(),
                    ..CellMask::default()
                })
            }
            CellKind::Plan | CellKind::Assertion | CellKind::Diff | CellKind::Markdown => None,
            CellKind::Transform => Some(self.transform_mask(cell, names)),
            CellKind::EntityDetail => {
                let flags = self.entity_flags(cell, &columns);
                Some(CellMask {
                    names,
                    flags,
                    ..CellMask::default()
                })
            }
            _ => Some(self.query_mask(cell, names)),
        }
    }

    fn own_flags(&self, id: &str, count: usize) -> Vec<bool> {
        self.own
            .get(id)
            .map(|own| own.flags.clone())
            .filter(|flags| flags.len() == count)
            .unwrap_or_else(|| vec![false; count])
    }

    /// Whether what reads `read` of `input` reads a masked column.
    fn reads_masked(&mut self, input: &str, read: &ColumnRead) -> bool {
        if let Some(mask) = self.mask(input) {
            return mask.hides_read(read);
        }
        let known = self.saved.as_ref().is_none_or(|kept| kept.contains(input));
        !known && ruled_unseen(read)
    }

    fn kpi_is_masked(&mut self, cell: &Cell) -> bool {
        let Some(input) = cell
            .spec
            .get("input")
            .and_then(Value::as_str)
            .and_then(|input| self.resolve(input))
        else {
            return false;
        };
        // The notebook and the command line read an inline KPI differently.
        let shown = spec_with_default_tile(&cell.spec, &self.columns(&input));
        let inline = KpiCellSpec::parse(&cell.spec).ok();
        let baseline = shown
            .baseline
            .as_deref()
            .and_then(|baseline| self.resolve(baseline));
        let tiles = shown
            .tiles
            .iter()
            .chain(inline.iter().flat_map(|spec| &spec.tiles));
        for tile in tiles {
            let mut reads: Vec<(&str, ColumnRead)> = tile
                .kpi
                .columns_read()
                .into_iter()
                .map(|read| (input.as_str(), read))
                .collect();
            if matches!(tile.kpi.comparison, Some(Comparison::Baseline)) {
                // Without a cell, the baseline is the input's previous run.
                let from = baseline.as_deref().unwrap_or(&input);
                reads.extend(tile.kpi.value.column_read().map(|read| (from, read)));
            }
            if reads
                .iter()
                .any(|(cell, read)| self.reads_masked(cell, read))
            {
                return true;
            }
        }
        false
    }

    /// Whether the formula reads a masked value: it names a cell and one of
    /// its masked columns, or a cell with some without saying which column.
    fn scalar_is_masked(&mut self, cell: &Cell) -> bool {
        let formula = cell.source.to_lowercase();
        let mentions = |name: &str| !name.is_empty() && formula.contains(&name.to_lowercase());
        let others = &self.model().cells;
        let others = others.iter().filter(|other| {
            other.id != cell.id && (mentions(other.relation_name()) || mentions(&other.id))
        });
        let others: Vec<String> = others.map(|other| other.id.clone()).collect();
        others.iter().any(|other| {
            let Some(mask) = self.mask(other) else {
                return false;
            };
            mask.value
                || mask.hidden_names().any(|name| mentions(name))
                || !mask.names.iter().any(|name| mentions(name))
        })
    }

    fn transform_mask(&mut self, cell: &Cell, names: Vec<String>) -> CellMask {
        let own = self.own_flags(&cell.id, names.len());
        let inputs: Vec<String> = cell
            .spec_inputs()
            .iter()
            .filter_map(|input| self.resolve(input))
            .collect();
        let mut hidden = Vec::new();
        let mut renamed = Vec::new();
        for input in &inputs {
            if let Some(mask) = self.mask(input) {
                hidden.extend(mask.hidden_names().cloned());
                renamed.extend(mask.renamed.iter().cloned());
            }
        }
        if hidden.is_empty() {
            return CellMask {
                names,
                flags: own,
                ..CellMask::default()
            };
        }
        let spec: TransformCellSpec = spec::read(&cell.spec);
        let pivots = spec
            .steps
            .iter()
            .any(|step| matches!(step, TransformStep::Pivot { .. }));
        let labels: Vec<(String, String)> = inputs
            .iter()
            .filter_map(|input| self.model().cell(input))
            .map(|c| (c.id.clone(), c.relation_name().to_string()))
            .collect();
        let from_inputs = match compile_named(&spec, &labels) {
            Ok(compiled) if !pivots => {
                traced(Some(DatabaseType::DuckDb), &compiled.sql, &hidden, &names)
            }
            _ => vec![true; names.len()],
        };
        if pivots {
            let names_of = |id: &str| -> Vec<String> {
                self.columns(id).into_iter().map(|c| c.name).collect()
            };
            let input = spec.input.as_deref().map(names_of).unwrap_or_default();
            let steps = &spec.steps;
            let known = columns_before(steps, steps.len(), &input, &names_of, &|_| Vec::new());
            renamed.extend(names.iter().filter(|name| !known.contains(name)).cloned());
        }
        CellMask {
            flags: own
                .iter()
                .zip(&from_inputs)
                .map(|(a, b)| *a || *b)
                .collect(),
            names,
            renamed,
            ..CellMask::default()
        }
    }

    /// The masks of a cell that ran a query, or was imported.
    fn query_mask(&mut self, cell: &Cell, names: Vec<String>) -> CellMask {
        let id = cell.id.as_str();
        let mut flags = self.own_flags(id, names.len());
        let grid = self.own.get_mut(id).and_then(|own| own.grid.take());
        if cell.kind == CellKind::Sql {
            let mut followed = Vec::new();
            for (engine, dialects, local) in self.readings(cell) {
                let reads = self.reads(cell, &dialects, local);
                let mut hidden = Vec::new();
                let mut values = HashSet::new();
                for read in &reads {
                    if let Some(mask) = self.mask(read) {
                        if mask.value {
                            values.insert(read.clone());
                        }
                        hidden.extend(mask.hidden_names().cloned());
                    }
                }
                if !hidden.is_empty() || !values.is_empty() {
                    let sql = self.plain_sql(cell, &dialects, &values, &mut hidden);
                    followed.push((engine, sql, hidden));
                }
            }
            let moved = self.moved.get(id).cloned();
            if !followed.is_empty() || moved.is_some() {
                // Masked when any of the readings says so.
                let follow = |names: &[String]| {
                    let mut flags = match &moved {
                        Some(moved) => moved.flags_of(names),
                        None => vec![false; names.len()],
                    };
                    for (engine, sql, hidden) in &followed {
                        let more = match sql {
                            Some(sql) => traced(*engine, sql, hidden, names),
                            None => vec![true; names.len()],
                        };
                        for (flag, more) in flags.iter_mut().zip(more) {
                            *flag |= more;
                        }
                    }
                    flags
                };
                for (flag, hidden) in flags.iter_mut().zip(follow(&names)) {
                    *flag |= hidden;
                }
                if let Some((names, masked)) = &grid {
                    let hidden = follow(names);
                    let missing: Vec<String> = names
                        .iter()
                        .zip(masked)
                        .zip(hidden)
                        .filter(|((_, masked), hidden)| *hidden && !**masked)
                        .map(|((name, _), _)| name.clone())
                        .collect();
                    if !missing.is_empty() {
                        self.for_grids.push((id.to_string(), missing));
                    }
                }
            }
        }
        CellMask {
            names,
            flags,
            ..CellMask::default()
        }
    }

    /// The columns of the rows an entity detail cell shows, whichever of its
    /// tables they are from.
    fn entity_flags(&mut self, cell: &Cell, columns: &[ResultColumn]) -> Vec<bool> {
        let spec = EntityDetailSpec::from_spec(&cell.spec);
        let mut flags = self.own_flags(&cell.id, columns.len());
        let hidden: Vec<String> = match &spec.source {
            EntitySource::Row { cell, .. } => self
                .resolve(cell)
                .and_then(|source| self.mask(&source))
                .map(|mask| mask.hidden_names().cloned().collect())
                .unwrap_or_default(),
            EntitySource::Parameter { .. } => Vec::new(),
        };
        let rules = MaskingRules::load();
        let overrides = overrides_of(None);
        for (flag, column) in flags.iter_mut().zip(columns) {
            *flag = *flag
                || hidden.iter().any(|name| same_name(name, &column.name))
                || spec.relationships.iter().any(|rel| {
                    let table = rel.related_table();
                    table_column_is_masked(
                        &rules,
                        &overrides,
                        table.schema.as_deref(),
                        &table.name,
                        &column.name,
                    ) || rel.columns.iter().any(|(key, related)| {
                        same_name(related, &column.name)
                            && hidden.iter().any(|name| same_name(name, key))
                    })
                });
        }
        flags
    }

    /// `cell`'s SQL with a plain word for each `{{reference}}`, so that it can be
    /// followed. The words for the scalars in `values`, and for cells that are
    /// gone, are added to `hidden`. `None` when a parameter names a column or
    /// table.
    fn plain_sql(
        &self,
        cell: &Cell,
        dialects: &Dialects,
        values: &HashSet<String>,
        hidden: &mut Vec<String>,
    ) -> Option<String> {
        let model = self.model();
        let mut sql = String::with_capacity(cell.source.len());
        let mut last = 0;
        for (n, reference) in cell_references(model, cell, dialects).iter().enumerate() {
            let word = match &reference.target {
                RefTarget::Cell(token) => match model.resolve(token) {
                    Some(target) if target.kind != CellKind::Scalar => format!("sqlly_ref_{n}"),
                    Some(target) if !values.contains(&target.id) => "0".to_string(),
                    _ => {
                        let word = format!("sqlly_masked_{n}");
                        hidden.push(word.clone());
                        word
                    }
                },
                RefTarget::Param { name, .. } => {
                    let is_value = match self.of {
                        Cells::Open(_) => {
                            let ty = &model.parameter(name)?.ty;
                            !matches!(ty, ParamType::Identifier { .. })
                        }
                        Cells::Made(_, origin) => {
                            let mut values = origin.value_parameters.iter();
                            values.any(|value| value.eq_ignore_ascii_case(name))
                        }
                    };
                    if !is_value {
                        return None;
                    }
                    "0".to_string()
                }
            };
            sql.push_str(&cell.source[last..reference.start]);
            sql.push_str(&word);
            last = reference.end;
        }
        sql.push_str(&cell.source[last..]);
        Some(sql)
    }
}

/// Whether a column of a result that is not at hand, nor its engine, could be
/// masked.
fn ruled_unseen(read: &ColumnRead) -> bool {
    let rules = MaskingRules::load();
    let overrides = ConnectionStore::global().masking_of_any();
    match read {
        ColumnRead::Named(name) => should_mask_field(&rules, &overrides, name, None, None),
        ColumnRead::First => {
            rules.enabled && !(rules.patterns.is_empty() && overrides.include.is_empty())
        }
    }
}

/// The cells that SQL cell `cell` of `doc` reads.
pub(super) fn cells_read(
    doc: &ShellDoc,
    cell: &Cell,
    dialects: &Dialects,
    local: bool,
) -> BTreeSet<String> {
    let model = doc.model();
    let mut reads: BTreeSet<String> = cell_references(model, cell, dialects)
        .iter()
        .filter_map(|r| match &r.target {
            RefTarget::Cell(token) => model.resolve(token).map(|c| c.id.clone()),
            RefTarget::Param { .. } => None,
        })
        .collect();
    if local {
        // Local data can also be read by a table's name.
        let words = identifiers(&cell.source);
        let named = |name: Option<String>| {
            name.is_some_and(|name| words.iter().any(|word| same_name(word, &name)))
        };
        for other in model.cells.iter().filter(|c| c.id != cell.id) {
            if named(doc.local_relation(&other.id)) || named(doc.materialized_as(&other.id)) {
                reads.insert(other.id.clone());
            }
        }
    }
    reads
}

/// Whether anything can be masked at all.
fn masking_is_on() -> bool {
    let rules = MaskingRules::load();
    let overrides = ConnectionStore::global().masking_of_any();
    let ruled = rules.enabled && !(rules.patterns.is_empty() && overrides.include.is_empty());
    ruled || crate::tool_dialog::any_mask_format()
}

/// The columns masked with "Mask here" in the results on screen, by cell.
type ByHand = HashMap<String, Vec<String>>;

/// What is masked now of an output that was made from `origin`.
fn mask_of(origin: &Origin, by_hand: &ByHand) -> Option<Arc<CellMask>> {
    let names: Vec<String> = origin.columns.iter().map(|c| c.name.clone()).collect();
    if !origin.known {
        let on = masking_is_on() || !by_hand.is_empty();
        return on.then(|| Arc::new(CellMask::all(names)));
    }
    let mut model = NotebookDoc::empty("", "");
    let mut done: HashMap<String, Option<Arc<CellMask>>> = HashMap::new();
    let mut outputs: HashMap<&str, Arc<CellOutput>> = HashMap::new();
    let mut kept = HashSet::new();
    for input in &origin.inputs {
        let id = input.cell_id.as_str();
        let mask = mask_of(input, by_hand);
        // A cell can be read twice: its output now and the one before it.
        let mask = match (done.remove(id).flatten(), mask) {
            (Some(a), Some(b)) => Some(Arc::new((*a).clone().beside(&b))),
            (a, b) => a.or(b),
        };
        done.insert(id.to_string(), mask);
        if model.cell(id).is_none() {
            model.cells.push(input.cell());
            outputs.insert(id, Arc::new(columns_only(input)));
        }
        if input.run_id.is_some() {
            kept.insert(id.to_string());
        }
    }
    let cell = Arc::new(origin.cell());
    let id = cell.id.clone();
    model.cells.retain(|input| input.id != id);
    model.cells.push((*cell).clone());
    let mut own = HashMap::new();
    if has_own_columns(&cell) {
        let source = match cell.kind {
            CellKind::Table => spec::read::<TableCellSpec>(&cell.spec).directive_text(),
            _ => cell.source.clone(),
        };
        let overrides = overrides_on(origin.connection_id);
        let engine = origin.naming_engine();
        let asked = Asked {
            sql: &source,
            ran: false,
            statement: (cell.kind == CellKind::Sql).then_some((origin.engine, Some(&*source))),
        };
        let mut flags = ruled(engine, &origin.columns, asked, &overrides);
        let by_hand = by_hand.get(&id).into_iter().flatten();
        for hidden in by_hand {
            for (flag, name) in flags.iter_mut().zip(&names) {
                *flag |= same_name(hidden, name);
            }
        }
        let known = Own {
            columns: origin.columns.clone(),
            flags,
            grid: None,
        };
        own.insert(id.clone(), known);
    }
    outputs.insert(&origin.cell_id, Arc::new(columns_only(origin)));
    let mut pass = Pass {
        of: Cells::Made(&model, origin),
        output: &|id| outputs.get(id).cloned(),
        cells: HashMap::from([(id.clone(), cell)]),
        own,
        before: Rc::default(),
        done,
        busy: HashSet::new(),
        moved: HashMap::new(),
        saved: Some(kept),
        for_grids: Vec::new(),
    };
    pass.mask(&id)
}

/// As [`mask_of`], of an output of a saved run that did not say what it was
/// made from. The command line can have made it, which compares KPIs with the
/// previous run: nothing says what that value was made from.
fn mask_by_text(origin: &Origin, by_hand: &ByHand) -> Option<Arc<CellMask>> {
    let on = masking_is_on() || !by_hand.is_empty();
    if on && reads_previous_run(origin) {
        let names = origin.columns.iter().map(|c| c.name.clone());
        return Some(Arc::new(CellMask::all(names.collect())));
    }
    mask_of(origin, by_hand)
}

fn reads_previous_run(origin: &Origin) -> bool {
    let compares = |spec: KpiCellSpec| spec.baseline_is_previous_run() && spec.uses_baseline();
    origin.kind == CellKind::Kpi && KpiCellSpec::parse(&origin.spec).is_ok_and(compares)
        || origin.inputs.iter().any(reads_previous_run)
}

/// An output with the columns of the one made from `origin`, and no rows.
pub(super) fn columns_only(origin: &Origin) -> CellOutput {
    CellOutput::capped(
        origin.columns.clone(),
        Vec::new(),
        None,
        0,
        0,
        origin.run_id.clone().unwrap_or_default(),
        Fingerprint(String::new()),
        Provenance {
            engine: origin.engine,
            ..Provenance::default()
        },
    )
}

impl NotebookView {
    // ── Working the masks out ─────────────────────────────────────────────

    /// The results view that cell `id` shows: a SQL cell's, or the grid of a
    /// table cell.
    fn grid_of<'a>(&self, id: &str, cx: &'a App) -> Option<&'a ResultsView> {
        let own = self.cells.get(id).and_then(|rt| rt.results.as_ref());
        if let Some(results) = own {
            return Some(results.read(cx));
        }
        let table = self.visual.slots.get(id)?.view.read(cx);
        table.table.results.as_ref().map(|results| results.read(cx))
    }

    /// Changes with everything that [`Self::masks`] depends on. Asked for on
    /// every frame, so it reads no cell's text: what a cell shows was made
    /// from its text as it was when it ran.
    fn mask_stamp(&self, cx: &App) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.outputs.generation().hash(&mut h);
        self.doc.generation().hash(&mut h);
        masking_rules_revision().hash(&mut h);
        result_formatting_revision().hash(&mut h);
        let mut connections = BTreeSet::new();
        let mut unknown = false;
        for cell in self.doc.cells() {
            if let Some(results) = self.grid_of(cell.id, cx) {
                cell.id.hash(&mut h);
                results.notebook_mask_state().hash(&mut h);
            }
            if let Some(output) = self.outputs.get(cell.id) {
                match output.provenance.connection_id {
                    Some(id) => {
                        connections.insert(id);
                    }
                    None => unknown = true,
                }
                // What it read may be of any connection.
                let origin = output.provenance.origin.as_ref();
                unknown |= origin.is_some_and(|origin| !origin.inputs.is_empty());
            }
            if let Some(output) = self.analysis.outputs.get(cell.id) {
                output.run_id.hash(&mut h);
                (Arc::as_ptr(&output.rows) as usize).hash(&mut h);
                unknown = true;
            }
        }
        let store = ConnectionStore::global();
        for id in connections {
            let masking = store.last_masking(id);
            unknown |= masking.is_none();
            format!("{masking:?}").hash(&mut h);
        }
        if unknown {
            format!("{:?}", store.masking_of_any()).hash(&mut h);
        }
        h.finish()
    }

    /// The masks of the notebook's outputs as they are now.
    pub(crate) fn masks(&self, cx: &App) -> Rc<Masks> {
        let stamp = self.mask_stamp(cx);
        let known = self.outputs.masks.current.borrow().clone();
        if let Some((seen, masks)) = known
            && seen == stamp
        {
            return masks;
        }
        let output = |id: &str| {
            let analysis = || self.analysis.outputs.get(id).cloned().map(Arc::new);
            self.outputs.get(id).or_else(analysis)
        };
        let masks = Rc::new(self.work_out_masks(&output, cx));
        *self.outputs.masks.current.borrow_mut() = Some((stamp, masks.clone()));
        masks
    }

    /// Changes when a past run's outputs may have to be masked differently.
    pub(crate) fn saved_mask_state(&self, cx: &App) -> u64 {
        let profiles = ConnectionStore::global().list();
        let masks: Vec<String> = profiles
            .iter()
            .map(|profile| format!("{:?}{:?}", profile.id, profile.masking))
            .collect();
        hash_of((
            self.masks(cx).hash,
            masking_rules_revision(),
            result_formatting_revision(),
            masks,
        ))
    }

    /// The columns masked with "Mask here" in the results on screen: those
    /// masked in a grid, but not because a cell it read has them masked.
    fn masked_by_hand(&self, cx: &App) -> ByHand {
        let told = &self.outputs.masks.told_grids;
        let cells = self.doc.cells().filter_map(|cell| {
            let (names, masked) = self.grid_of(cell.id, cx)?.notebook_masks()?;
            let version = self.outputs.version(cell.id);
            let hidden: Vec<String> = names
                .into_iter()
                .zip(masked)
                .filter(|(name, masked)| {
                    *masked && !told.contains(&(cell.id.to_string(), version, name.clone()))
                })
                .map(|(name, _)| name)
                .collect();
            (!hidden.is_empty()).then(|| (cell.id.to_string(), hidden))
        });
        cells.collect()
    }

    /// The masks of the outputs a past run kept, under the rules of today.
    /// Each is masked by what it was made from. One that does not say so (an
    /// older version kept it) is read as the cell is now when the cell and
    /// what it reads are still the same, and is hidden otherwise.
    fn saved_masks(
        &self,
        details: &RunDetails,
        outputs: &BTreeMap<String, CellOutput>,
        by_hand: &ByHand,
    ) -> Masks {
        let mut masks = Masks {
            saved: Some(outputs.keys().cloned().collect()),
            ..Masks::default()
        };
        for (id, output) in outputs {
            let (mask, unknown) = self.saved_mask(id, output, Some(details), by_hand);
            if unknown {
                masks.unknown.insert(id.clone());
            }
            if let Some(mask) = mask {
                masks.cells.insert(id.clone(), mask);
            }
        }
        masks.hash = u64::from(masking_is_on() || !masks.cells.is_empty());
        masks
    }

    /// What is masked of an earlier `output` of cell `id`, and whether some
    /// of that is only because nothing says what it was made from.
    fn saved_mask(
        &self,
        id: &str,
        output: &CellOutput,
        details: Option<&RunDetails>,
        by_hand: &ByHand,
    ) -> (Option<Arc<CellMask>>, bool) {
        let origin = self.origin_of_saved(id, output, details);
        let mask = match output.provenance.origin {
            Some(_) => mask_of(&origin, by_hand),
            None => mask_by_text(&origin, by_hand),
        };
        let unknown = mask.is_some() && origin.has_unknown();
        (mask, unknown)
    }

    /// What an earlier `output` of cell `id` was made from.
    pub(super) fn origin_of_saved(
        &self,
        id: &str,
        output: &CellOutput,
        details: Option<&RunDetails>,
    ) -> Arc<Origin> {
        let unknown = || {
            let gone = Cell::new(id, CellKind::Sql, Default::default());
            let cell = self.doc.model().cell(id).unwrap_or(&gone);
            Arc::new(Origin::unknown(cell, output.columns.clone(), None))
        };
        match &output.provenance.origin {
            Some(origin) => origin.clone(),
            None if self.made_by_cell_as_now(id, output, details) => {
                let output = self.with_origin_now(id, output.clone());
                output.provenance.origin.unwrap_or_else(unknown)
            }
            None => unknown(),
        }
    }

    /// Whether cell `id` as it is now, with the cells it reads, is what made
    /// `output`, going by the hashes kept with it.
    fn made_by_cell_as_now(
        &self,
        id: &str,
        output: &CellOutput,
        details: Option<&RunDetails>,
    ) -> bool {
        let Some(now) = self.doc.cell_fingerprint(id) else {
            return false;
        };
        output.fingerprint == now.value
            || details.is_some_and(|details| self.ran_as_now(id, details, 0))
    }

    /// Whether the text of cell `id`, and of every cell it reads, was the
    /// same in the run that `details` are of.
    fn ran_as_now(&self, id: &str, details: &RunDetails, depth: usize) -> bool {
        let Some(now) = self.doc.cell_fingerprint(id) else {
            return false;
        };
        let Some(then) = details.fingerprints.get(id) else {
            return false;
        };
        if then.source != now.parts.source || then.kind_spec != now.parts.kind_spec {
            return false;
        }
        let reads = self.doc.dependencies(id);
        then.upstream == now.parts.upstream
            || (depth < sqlly_services::notebook::origin::MAX_DEPTH
                && !reads.is_empty()
                && reads
                    .iter()
                    .all(|read| self.ran_as_now(read, details, depth + 1)))
    }

    /// Masks of the outputs on screen that were made from an earlier output
    /// or text of a cell than the one it has now.
    fn moved_masks(&self, output: OutputOf<'_>) -> HashMap<String, Arc<CellMask>> {
        let nothing = ByHand::new();
        let cells = self.doc.model().cells.iter().filter_map(|cell| {
            let origin = output(&cell.id)?.provenance.origin.clone()?;
            let moved = origin.inputs.iter().any(|input| {
                let now = output(&input.cell_id).map(|output| output.run_id.clone());
                input.run_id.is_none() || input.run_id != now
            });
            let mask = moved.then(|| mask_of(&origin, &nothing)).flatten()?;
            Some((cell.id.clone(), mask))
        });
        cells.collect()
    }

    fn work_out_masks(&self, output: OutputOf<'_>, cx: &App) -> Masks {
        let before = self.outputs.masks.last();
        let moved = self.moved_masks(output);
        let mut cells = HashMap::new();
        let mut own = HashMap::new();
        // A cell that is gone can leave outputs made from its masked columns.
        let mut masked = !before.cells.is_empty() || !moved.is_empty();
        for cell in &self.doc.model().cells {
            let output = output(&cell.id);
            let cell = match &output {
                Some(output) => self.as_run(cell, output),
                None => Arc::new(cell.clone()),
            };
            cells.insert(cell.id.clone(), cell.clone());
            if !has_own_columns(&cell) {
                continue;
            }
            let Some(known) = self.own_masks(&cell, output.as_deref(), cx) else {
                continue;
            };
            masked |= known.flags.contains(&true);
            own.insert(cell.id.clone(), known);
        }
        // Most notebooks end here, without a look at how the cells connect.
        if !masked {
            return Masks::default();
        }
        let mut pass = Pass {
            of: Cells::Open(&self.doc),
            output,
            cells,
            own,
            before,
            done: HashMap::new(),
            busy: HashSet::new(),
            moved,
            saved: None,
            for_grids: Vec::new(),
        };
        for cell in &self.doc.model().cells {
            pass.mask(&cell.id);
        }
        let cells: HashMap<String, Arc<CellMask>> = pass
            .done
            .into_iter()
            .filter_map(|(id, mask)| Some((id, mask?)))
            .collect();
        let mut sorted: Vec<(&String, &Arc<CellMask>)> = cells.iter().collect();
        sorted.sort_by_key(|(id, _)| *id);
        // 0 stands for no masks.
        let hash = if sorted.is_empty() {
            0
        } else {
            hash_of(&sorted).max(1)
        };
        let runs = cells
            .keys()
            .filter_map(|id| Some((id.clone(), output(id)?.run_id.clone())))
            .collect();
        Masks {
            cells,
            runs,
            for_grids: pass.for_grids,
            hash,
            ..Masks::default()
        }
    }

    /// `cell` as it was when it made `output`.
    fn as_run(&self, cell: &Cell, output: &CellOutput) -> Arc<Cell> {
        match self.analysis.ran.get(&cell.id) {
            Some(spec) => {
                let mut ran = cell.clone();
                ran.spec = spec.clone();
                Arc::new(ran)
            }
            None => self.outputs.masks.as_run(cell, &output.run_id),
        }
    }

    /// Keep cell `id` as its run finds it, unless that was done before: an
    /// edit while it runs says nothing about the result either.
    pub(super) fn note_run(&self, id: &str) {
        let run_id = self.cells.get(id).and_then(|rt| rt.run_id.as_deref());
        let known = run_id.and_then(|run_id| self.outputs.masks.as_started(id, run_id));
        if known.is_none() {
            self.note_run_now(id);
        }
    }

    /// As [`Self::note_run`], for a cell whose query is only built now: it may
    /// have been edited while it waited.
    pub(super) fn note_run_now(&self, id: &str) {
        let run_id = self.cells.get(id).and_then(|rt| rt.run_id.clone());
        let Some(started) = run_id.and_then(|run_id| self.started_now(id, run_id)) else {
            return;
        };
        let mut all = self.outputs.masks.started.borrow_mut();
        all.insert(id.to_string(), Rc::new(started));
    }

    /// The settings that analysis cell `id` runs with, or ran with last.
    pub(super) fn started_spec(&self, id: &str) -> Value {
        let run_id = self.cells.get(id).and_then(|rt| rt.run_id.as_deref());
        run_id
            .and_then(|run_id| self.outputs.masks.as_started(id, run_id))
            .map(|cell| cell.spec.clone())
            .unwrap_or_else(|| self.doc.spec(id))
    }

    /// The settings of analysis cell `id` that made what it shows.
    fn ran_spec(&self, id: &str) -> Value {
        let ran = self.analysis.ran.get(id).cloned();
        ran.unwrap_or_else(|| self.doc.spec(id))
    }

    fn own_masks(&self, cell: &Cell, output: Option<&CellOutput>, cx: &App) -> Option<Own> {
        let results = self.grid_of(&cell.id, cx);
        let grid = results.and_then(|r| r.notebook_masks());
        let columns = match (output, results.and_then(|r| r.result_set_at(0))) {
            (Some(output), _) => output.columns.clone(),
            (None, Some(set)) => set.columns.clone(),
            (None, None) => return None,
        };
        let engine = match output {
            Some(output) => output.provenance.naming_engine(),
            None => results.and_then(|r| r.only_engine()),
        };
        let mut flags = if cell.kind == CellKind::Table {
            // Its own `-- sqlly mask=` lines; the rest comes from its input.
            let directives = spec::read::<TableCellSpec>(&cell.spec).directive_text();
            let none = MaskingOverrides::default();
            let asked = Asked {
                sql: &directives,
                ran: true,
                statement: None,
            };
            self.ruled_cached(&cell.id, engine, &columns, asked, &none)
        } else {
            let sql = results.and_then(|r| r.query_sql());
            let ran_on = match output {
                Some(output) => output.provenance.engine,
                None => engine,
            };
            // The cell's text may have been changed since the output was made.
            let made_by = output
                .and_then(|output| output.provenance.origin.as_deref())
                .filter(|origin| origin.known)
                .map(|origin| origin.source.as_str());
            let asked = Asked {
                sql: sql.unwrap_or(&cell.source),
                ran: sql.is_some(),
                statement: (cell.kind == CellKind::Sql).then_some((ran_on, sql.or(made_by))),
            };
            let overrides = overrides_of(output.map(|o| &o.provenance));
            self.ruled_cached(&cell.id, engine, &columns, asked, &overrides)
        };
        if let Some((names, masked)) = &grid
            && names.len() == columns.len()
            && names.iter().zip(&columns).all(|(n, c)| *n == c.name)
        {
            for (flag, masked) in flags.iter_mut().zip(masked) {
                *flag |= *masked;
            }
        }
        Some(Own {
            columns,
            flags,
            grid,
        })
    }

    /// [`ruled`], which reads settings files, once per question.
    fn ruled_cached(
        &self,
        id: &str,
        engine: Option<DatabaseType>,
        columns: &[ResultColumn],
        asked: Asked<'_>,
        overrides: &MaskingOverrides,
    ) -> Vec<bool> {
        let names: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();
        let masks = format!("{overrides:?}");
        let settings = (masking_rules_revision(), result_formatting_revision());
        let question = format!("{engine:?} {asked:?}");
        let question = hash_of((question, names, masks, settings));
        if let Some((seen, flags)) = self.outputs.masks.ruled.borrow().get(id)
            && *seen == question
        {
            return flags.clone();
        }
        let flags = ruled(engine, columns, asked, overrides);
        let mut known = self.outputs.masks.ruled.borrow_mut();
        known.insert(id.to_string(), (question, flags.clone()));
        flags
    }

    /// Tell the grids and the document of masks that changed: a grid also
    /// masks what its cell read from a masked cell, and query history leaves
    /// out a scalar made from a masked column.
    pub(crate) fn sync_masks(&mut self, cx: &mut Context<Self>) {
        let masks = self.masks(cx);
        for (id, columns) in &masks.for_grids {
            let Some(results) = self.cells.get(id).and_then(|rt| rt.results.clone()) else {
                continue;
            };
            let version = self.outputs.version(id);
            for column in columns {
                let asked = (id.clone(), version, column.clone());
                if self.outputs.masks.told_grids.insert(asked) {
                    results.update(cx, |results, cx| results.mask_column_here(column, cx));
                }
            }
        }
        if masks.hash == self.outputs.masks.told {
            return;
        }
        self.outputs.masks.told = masks.hash;
        let scalars = masks.cells.iter().filter(|(_, mask)| mask.value);
        self.doc
            .set_masked_scalars(scalars.map(|(id, _)| id.clone()).collect());
        // A filter or search on a column that is masked now no longer applies.
        let this = cx.weak_entity();
        cx.defer(move |cx| {
            this.update(cx, |this, cx| this.recompute_filtered(cx)).ok();
        });
    }

    // ── What may be shown ─────────────────────────────────────────────────

    /// The current output of `id` as it may be shown.
    pub(crate) fn shown_output(&self, id: &str, cx: &App) -> Option<Arc<CellOutput>> {
        let output = self.outputs.get(id)?;
        let masks = self.masks(cx);
        Some(self.shown_copy(id, output, &masks))
    }

    pub(crate) fn shown_copy(
        &self,
        id: &str,
        output: Arc<CellOutput>,
        masks: &Masks,
    ) -> Arc<CellOutput> {
        if !masks.any(id) {
            return output;
        }
        let version = self.outputs.version(id);
        let known = self.outputs.masks.shown.borrow().get(id).cloned();
        if let Some((seen, hash, shown)) = known
            && (seen, hash) == (version, masks.hash)
            && version != 0
        {
            return shown;
        }
        let shown = Arc::new(
            masks
                .shown(id, &output)
                .unwrap_or_else(|| (*output).clone()),
        );
        let mut copies = self.outputs.masks.shown.borrow_mut();
        copies.insert(id.to_string(), (version, masks.hash, shown.clone()));
        shown
    }

    /// `filter`, unless it picks rows by a masked value: which rows are left
    /// would tell the value.
    pub(crate) fn unless_masked(
        &self,
        filter: Option<CrossFilter>,
        reader: &Cell,
        masks: &Masks,
    ) -> Option<CrossFilter> {
        let filter = filter?;
        let input_of = |id: &str| {
            let cell = self.doc.model().cell(id)?;
            self.resolve_cell(cell.spec.get("input").and_then(Value::as_str)?)
        };
        let masked = [input_of(&reader.id), input_of(&filter.source)]
            .into_iter()
            .flatten()
            .any(|input| masks.hides(&input, &filter.column));
        (!masked).then_some(filter)
    }

    /// `message`, an error from computing `id`, without the values it quotes
    /// when an input has masked columns.
    pub(crate) fn hide_values_in_error(
        &self,
        id: &str,
        message: DisplayMessage,
        cx: &App,
    ) -> DisplayMessage {
        let masks = self.masks(cx);
        let reads = self.doc.dependencies(id);
        if !reads.iter().any(|input| masks.any(input)) {
            return message;
        }
        let rules = MaskingRules {
            enabled: true,
            patterns: Vec::new(),
        };
        let text = crate::localization::message(&message);
        // `*`: it reads every column of its inputs.
        let own = MaskingOverrides::default();
        let hidden = mask_error_values_for_people(None, &rules, &own, "*", "", &text);
        if hidden == text {
            message
        } else {
            DisplayMessage::from(hidden)
        }
    }

    // ── Analysis cells ────────────────────────────────────────────────────

    /// Keep what made the result that analysis cell `id` shows from now on.
    pub(super) fn note_made(&mut self, id: &str) {
        self.outputs.masks.read.borrow_mut().remove(id);
        match self.outputs.masks.started(id) {
            Some(started) => self.analysis.made.insert(id.to_string(), started),
            None => self.analysis.made.remove(id),
        };
    }

    fn read_masks(&self, id: &str, cx: &App) -> Rc<ReadMasks> {
        let replaced: Vec<&Origin> = self
            .analysis
            .made
            .get(id)
            .into_iter()
            .flat_map(|made| &made.origin.inputs)
            .filter(|input| {
                let registered = self.outputs.get(&input.cell_id).map(|o| o.run_id.clone());
                let now = registered.or_else(|| {
                    let output = self.analysis.outputs.get(&input.cell_id)?;
                    Some(output.run_id.clone())
                });
                input.run_id.is_none() || input.run_id != now
            })
            .collect();
        let baseline = self.analysis.baselines.get(id);
        if replaced.is_empty() && baseline.is_none() {
            return Rc::default();
        }
        let state = hash_of((self.mask_stamp(cx), self.saved_mask_state(cx)));
        if let Some((seen, read)) = self.outputs.masks.read.borrow().get(id)
            && *seen == state
        {
            return read.clone();
        }
        let by_hand = self.masked_by_hand(cx);
        let read = Rc::new(ReadMasks {
            replaced: Replaced::all(replaced, &by_hand),
            baseline: baseline.and_then(|origin| mask_of(origin, &by_hand)),
        });
        let mut all = self.outputs.masks.read.borrow_mut();
        all.insert(id.to_string(), (state, read.clone()));
        read
    }

    /// The columns of profile cell `id`'s input that are masked.
    pub(crate) fn masked_in_profile(&self, id: &str, cx: &App) -> Vec<String> {
        let spec = ProfileCellSpec::from_spec(&self.ran_spec(id));
        let (masks, read) = (self.masks(cx), self.read_masks(id, cx));
        let Some(input) = self.resolve_cell(&spec.input) else {
            return Vec::new();
        };
        let mut names: Vec<String> = Vec::new();
        for mask in [masks.get(&input), read.of(&input)].into_iter().flatten() {
            names.extend(mask.hidden_names().cloned());
        }
        names
    }

    /// Which of the `count` checks of assertion cell `id` read a masked
    /// column.
    pub(crate) fn masked_assertions(&self, id: &str, count: usize, cx: &App) -> Vec<bool> {
        let spec = AssertionCellSpec::from_spec(&self.ran_spec(id));
        self.masked_checks(&spec, count, &self.masks(cx), &self.read_masks(id, cx))
    }

    fn masked_checks(
        &self,
        spec: &AssertionCellSpec,
        count: usize,
        masks: &Masks,
        read: &ReadMasks,
    ) -> Vec<bool> {
        let Some(input) = self.resolve_cell(&spec.input) else {
            return vec![masks.hash != 0 || read.any(); count];
        };
        if spec.assertions.len() != count {
            // The checks were edited since: any could be about any column.
            return vec![masks.any(&input) || read.any() || masks.saved.is_some(); count];
        }
        let reads = |cell: &str, column: &ColumnRead| {
            let now = match masks.get(cell) {
                Some(mask) => mask.hides_read(column),
                None => {
                    let known = masks.saved.as_ref().is_none_or(|kept| kept.contains(cell))
                        || read.replaced.contains_key(cell);
                    !known && ruled_unseen(column)
                }
            };
            now || read.of(cell).is_some_and(|mask| mask.hides_read(column))
        };
        let in_baseline = |name: &String| read.baseline.as_ref().is_some_and(|m| m.hides(name));
        let named = |cell: &str, name: &String| reads(cell, &ColumnRead::Named(name.clone()));
        spec.assertions
            .iter()
            .map(|check| match &check.assertion {
                Assertion::RowCount { .. } | Assertion::Duration { .. } => false,
                Assertion::Unique { columns } => columns.iter().any(|name| named(&input, name)),
                Assertion::NotNull { column, .. }
                | Assertion::ValueRange { column, .. }
                | Assertion::AcceptedValues { column, .. }
                | Assertion::Regex { column, .. }
                | Assertion::Freshness { column, .. } => named(&input, column),
                Assertion::DistributionDrift { column, .. } => {
                    named(&input, column) || in_baseline(column)
                }
                Assertion::Referential {
                    column,
                    parent,
                    parent_column,
                } => {
                    named(&input, column)
                        || self
                            .resolve_cell(parent)
                            .is_some_and(|parent| named(&parent, parent_column))
                }
                Assertion::KpiThreshold { value, .. } => {
                    value.column_read().is_some_and(|read| reads(&input, &read))
                }
            })
            .collect()
    }

    /// The failing rows of assertion cell `id` as they may be shown.
    pub(crate) fn shown_sample(
        &self,
        id: &str,
        sample: &FailingSample,
        cx: &App,
    ) -> Vec<Vec<CellValue>> {
        let spec = AssertionCellSpec::from_spec(&self.ran_spec(id));
        let (masks, read) = (self.masks(cx), self.read_masks(id, cx));
        let flags = match self.resolve_cell(&spec.input) {
            Some(input) => {
                let mut flags = masks.flags_for(&input, &sample.columns);
                if let Some(mask) = read.of(&input) {
                    for (flag, masked) in flags.iter_mut().zip(mask.flags_for(&sample.columns)) {
                        *flag |= masked;
                    }
                }
                flags
            }
            None => vec![masks.hash != 0 || read.any(); sample.columns.len()],
        };
        hide_columns(&sample.rows, &flags)
    }

    /// Which of `columns` are masked in one side of a diff, whose rows came
    /// from the output `made`.
    fn diff_side_flags(
        &self,
        side: &DiffSide,
        columns: &[ResultColumn],
        made: Option<&CellOutput>,
        masks: &Masks,
        cx: &App,
    ) -> Vec<bool> {
        let Some(cell) = self.resolve_cell(&side.cell) else {
            return vec![masks.hash != 0 || masking_is_on(); columns.len()];
        };
        let mut flags = match side.source {
            SideSource::Current => masks.flags_for(&cell, columns),
            _ => vec![made.is_none() && masking_is_on(); columns.len()],
        };
        let made = made.map(|made| self.saved_mask(&cell, made, None, &self.masked_by_hand(cx)));
        if let Some((Some(mask), _)) = made {
            for (flag, masked) in flags.iter_mut().zip(mask.flags_for(columns)) {
                *flag |= masked;
            }
        }
        flags
    }

    /// Whether values of diff cell `id` are hidden because nothing says what
    /// one of its sides was made from.
    pub(crate) fn diff_of_unknown(&self, id: &str, cx: &App) -> bool {
        let spec = DiffCellSpec::from_spec(&self.ran_spec(id));
        let Some((left, right)) = self.analysis.diff_sides.get(id) else {
            return false;
        };
        let by_hand = self.masked_by_hand(cx);
        [(&spec.left, left), (&spec.right, right)]
            .into_iter()
            .filter_map(|(side, made)| Some((self.resolve_cell(&side.cell)?, made)))
            .any(|(cell, made)| self.saved_mask(&cell, made, None, &by_hand).1)
    }

    /// Diff cell `id`'s result as it may be shown.
    pub(crate) fn shown_diff(
        &self,
        id: &str,
        diff: &OutputDiff,
        left: &[ResultColumn],
        right: &[ResultColumn],
        cx: &App,
    ) -> OutputDiff {
        let spec = DiffCellSpec::from_spec(&self.ran_spec(id));
        let masks = self.masks(cx);
        let made = self.analysis.diff_sides.get(id);
        let made_left = made.map(|(left, _)| left);
        let made_right = made.map(|(_, right)| right);
        let left_flags = self.diff_side_flags(&spec.left, left, made_left, &masks, cx);
        let right_flags = self.diff_side_flags(&spec.right, right, made_right, &masks, cx);
        hide_diff(diff, &spec, (left, &left_flags), (right, &right_flags))
    }

    /// Which columns of an entity detail cell's selected row, and of the rows
    /// of its relationship `index`, are masked.
    pub(crate) fn masked_in_entity(
        &self,
        id: &str,
        index: Option<usize>,
        columns: &[ResultColumn],
        cx: &App,
    ) -> Vec<bool> {
        let spec = EntityDetailSpec::from_spec(&self.ran_spec(id));
        let masks = self.masks(cx);
        let source = match &spec.source {
            EntitySource::Row { cell, .. } => self.resolve_cell(cell),
            EntitySource::Parameter { .. } => None,
        };
        let output = source
            .as_deref()
            .and_then(|source| self.outputs.get(source));
        let provenance = output.as_deref().map(|o| &o.provenance);
        let first = (
            provenance.and_then(|p| p.naming_engine()),
            overrides_of(provenance),
        );
        let relation = index.and_then(|index| spec.relationships.get(index));
        let table = relation.map_or(spec.table.clone(), |rel| rel.related_table());
        let read = self.read_masks(id, cx);
        let mask = source.as_deref().and_then(|source| masks.get(source));
        let replaced = source.as_deref().and_then(|source| read.of(source));
        // The rows shown can be of another connection than the source's now.
        let replaced_on = read.replaced.values();
        let connections: Vec<(Option<DatabaseType>, MaskingOverrides)> = std::iter::once(first)
            .chain(replaced_on.map(|r| (r.engine, overrides_on(r.connection))))
            .collect();
        let rules = MaskingRules::load();
        let by_name: Vec<Vec<bool>> = connections
            .iter()
            .map(|(engine, overrides)| ruled(*engine, columns, Asked::default(), overrides))
            .collect();
        columns
            .iter()
            .enumerate()
            .map(|(at, column)| {
                let name = column.name.as_str();
                let mut sources = [mask, replaced].into_iter().flatten();
                let from_source = sources.any(|mask| match relation {
                    None => mask.hides(name),
                    Some(rel) => {
                        mask.hidden_names().any(|hidden| same_name(hidden, name))
                            || rel
                                .columns
                                .iter()
                                .any(|(key, own)| same_name(own, name) && mask.hides(key))
                    }
                });
                from_source
                    || by_name.iter().any(|flags| flags[at])
                    || connections.iter().any(|(_, overrides)| {
                        let schema = table.schema.as_deref();
                        table_column_is_masked(&rules, overrides, schema, &table.name, name)
                    })
            })
            .collect()
    }

    // ── Past runs ─────────────────────────────────────────────────────────

    /// A past run as it may be shown: its outputs, and the figures of its
    /// checks and KPIs. Returns the cells whose values are hidden because
    /// nothing says what they were made from.
    pub(crate) fn hide_saved_run(
        &self,
        record: &mut RunRecord,
        outputs: &mut BTreeMap<String, CellOutput>,
        cx: &App,
    ) -> BTreeSet<String> {
        let ran = super::history::details_of(record);
        let by_hand = self.masked_by_hand(cx);
        let mut masks = self.saved_masks(&ran, outputs, &by_hand);
        for (id, output) in outputs.iter_mut() {
            if let Some(shown) = masks.shown(id, output) {
                *output = shown;
            }
        }
        let on = masking_is_on() || !by_hand.is_empty();
        let Some(details) = record.extra.get_mut(DETAILS_KEY) else {
            return masks.unknown;
        };
        let read_by_checks: BTreeMap<&String, Option<Arc<Origin>>> = ran
            .assertions
            .keys()
            .map(|id| (id, self.kept_origin(&record.run_id, &read_key(id))))
            .collect();
        self.mask_dropped_outputs(&ran, &read_by_checks, on, &by_hand, &mut masks);
        if let Some(kpis) = details.get_mut("kpis").and_then(Value::as_object_mut) {
            kpis.retain(|id, _| {
                if outputs.contains_key(id) {
                    return !masks.hides_value(id);
                }
                self.doc.model().cell(id).is_some()
                    && (!on || self.ran_as_now(id, &ran, 0))
                    && !self.mask_as_now(id, &by_hand).is_some_and(|m| m.value)
            });
        }
        let checks = details.get_mut("assertions").and_then(Value::as_object_mut);
        for (id, value) in checks.into_iter().flatten() {
            let Ok(mut outcomes) = serde_json::from_value::<Vec<AssertionOutcome>>(value.clone())
            else {
                *value = Value::Null;
                continue;
            };
            let masked = if self.same_settings(id, &ran) {
                let spec = AssertionCellSpec::from_spec(&self.doc.spec(id));
                let baseline = match self.kept_origin(&record.run_id, &compared_key(id)) {
                    _ if !spec.needs_baseline() => None,
                    Some(origin) => mask_of(&origin, &by_hand),
                    // An older version or the command line kept the run.
                    None => on.then(|| Arc::new(CellMask::all(Vec::new()))),
                };
                let own = read_by_checks.get(id).and_then(|own| own.as_ref());
                let read = ReadMasks {
                    replaced: Replaced::all(own.iter().flat_map(|own| &own.inputs), &by_hand),
                    baseline,
                };
                self.masked_checks(&spec, outcomes.len(), &masks, &read)
            } else {
                vec![on; outcomes.len()]
            };
            for (outcome, masked) in outcomes.iter_mut().zip(masked) {
                if masked {
                    hide_evidence(outcome);
                }
            }
            *value = serde_json::to_value(&outcomes).unwrap_or(Value::Null);
        }
        masks.unknown
    }

    /// Whether cell `id` itself was the same in the run `ran`, whatever the
    /// cells it reads were.
    fn same_settings(&self, id: &str, ran: &RunDetails) -> bool {
        let now = self.doc.cell_fingerprint(id);
        now.zip(ran.fingerprints.get(id))
            .is_some_and(|(now, then)| {
                then.source == now.parts.source && then.kind_spec == now.parts.kind_spec
            })
    }

    /// The masks of cell `id` as it is now, when it made an output that was
    /// not kept.
    fn mask_as_now(&self, id: &str, by_hand: &ByHand) -> Option<Arc<CellMask>> {
        mask_by_text(&self.origin_now(id)?, by_hand)
    }

    /// Add to `masks` those of the cells that the checks of a past run read,
    /// when the run did not keep their outputs. `checks` has what was kept of
    /// what each check was made from, which tells the masks better.
    fn mask_dropped_outputs(
        &self,
        ran: &RunDetails,
        checks: &BTreeMap<&String, Option<Arc<Origin>>>,
        on: bool,
        by_hand: &ByHand,
        masks: &mut Masks,
    ) {
        let mut read: BTreeSet<String> = BTreeSet::new();
        for (id, own) in checks {
            let spec = AssertionCellSpec::from_spec(&self.doc.spec(id));
            let mut names = spec.parents();
            names.push(spec.input);
            let told = |cell: &String| {
                let mut inputs = own.iter().flat_map(|own| &own.inputs);
                inputs.any(|input| input.cell_id == *cell)
            };
            let cells = names.iter().filter_map(|name| self.resolve_cell(name));
            read.extend(cells.filter(|cell| !told(cell)));
        }
        for cell in read {
            let saved = masks.saved.get_or_insert_with(HashSet::new);
            if saved.contains(&cell) {
                continue;
            }
            let mask = if self.ran_as_now(&cell, ran, 0) {
                // Checks ask the rules for a column that this does not name.
                self.mask_as_now(&cell, by_hand)
            } else {
                on.then(|| Arc::new(CellMask::all(Vec::new())))
            };
            if let Some(mask) = mask {
                masks.cells.insert(cell, mask);
            }
        }
    }
}

/// Keep what a check found out, without the figures and values it saw.
pub(crate) fn hide_evidence(outcome: &mut AssertionOutcome) {
    let evidence = &mut outcome.evidence;
    for value in evidence.observed.values_mut() {
        *value = Metric::Text(HIDDEN_VALUE.into());
    }
    if !evidence.failing_values.is_empty() {
        evidence.failing_values = vec![HIDDEN_VALUE.into()];
    }
}

/// `profile` and `whole` without the statistics that tell values of the
/// columns in `masked`.
pub(crate) fn hide_profile(
    profile: &mut ResultProfile,
    whole: &mut Option<WholeTable>,
    masked: &[String],
) {
    let hidden = |name: &str| masked.iter().any(|m| same_name(m, name));
    for column in profile.columns.iter_mut().filter(|c| hidden(&c.name)) {
        column.top_values.clear();
        column.numeric = None;
        column.temporal = None;
        column.text = None;
        column.boolean = None;
    }
    let whole = whole.iter_mut().flat_map(|w| &mut w.columns);
    for column in whole.filter(|c| hidden(&c.name)) {
        column.min = None;
        column.max = None;
        column.mean = None;
        column.stddev = None;
        column.q25 = None;
        column.q50 = None;
        column.q75 = None;
    }
}

type Side<'a> = (&'a [ResultColumn], &'a [bool]);

fn hide_diff(
    diff: &OutputDiff,
    spec: &DiffCellSpec,
    left: Side<'_>,
    right: Side<'_>,
) -> OutputDiff {
    let mut shown = diff.clone();
    if !left.1.contains(&true) && !right.1.contains(&true) {
        return shown;
    }
    let side_hides = |side: Side<'_>, name: &str| {
        let mut named = side.0.iter().zip(side.1);
        named.any(|(column, hidden)| *hidden && same_name(&column.name, name))
    };
    // A column can have another name on the right.
    let hides = |name: &str| {
        let renamed = diff.schema.renamed.iter().map(|(a, b)| (a, b));
        let mut pairs = renamed.chain(&spec.column_map);
        side_hides(left, name)
            || side_hides(right, name)
            || pairs.any(|(a, b)| {
                (same_name(a, name) && side_hides(right, b))
                    || (same_name(b, name) && side_hides(left, a))
            })
    };
    let hide = |cell: &mut CellValue| {
        if !matches!(cell, CellValue::Null) {
            *cell = CellValue::String(HIDDEN_VALUE.into());
        }
    };
    let flags = |side: Side<'_>| -> Vec<bool> { side.0.iter().map(|c| hides(&c.name)).collect() };
    for (rows, flags) in [
        (&mut shown.removed, flags(left)),
        (&mut shown.added, flags(right)),
    ] {
        for row in rows {
            for (at, cell) in row.values.iter_mut().enumerate() {
                if flags.get(at).copied().unwrap_or(true) {
                    hide(cell);
                }
            }
        }
    }
    for row in &mut shown.changed {
        for (at, cell) in row.key.iter_mut().enumerate() {
            if spec.keys.get(at).is_none_or(|key| hides(key)) {
                hide(cell);
            }
        }
        for change in row.changes.iter_mut().filter(|c| hides(&c.column)) {
            hide(&mut change.left);
            hide(&mut change.right);
            change.numeric_delta = None;
        }
    }
    shown
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AI sees nothing of a file, but whose notebook it is does.
    #[test]
    fn a_person_sees_what_a_cell_reads_from_a_file() {
        let columns = ["email", "note"].map(String::from);
        let hidden = ["email".to_string()];
        for sql in [
            "SELECT c.email, f.note FROM customers c JOIN '/data/x.csv' f ON f.id = c.id",
            "SELECT c.email, f.note FROM customers c JOIN \"x.csv\" f ON f.id = c.id",
            "SELECT c.email, f.note FROM customers c JOIN raw.json f ON f.id = c.id",
            // A transform of a cell that is called like a file.
            "SELECT email, note FROM \"sales.csv\"",
        ] {
            for engine in [Some(DatabaseType::DuckDb), None] {
                let flags = traced(engine, sql, &hidden, &columns);
                assert_eq!(flags, [true, false], "{engine:?}: {sql}");
            }
        }
    }
}
