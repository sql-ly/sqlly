//! What the notebook's outputs are made from ([`Origin`]), noted when a cell
//! starts and kept with its output, and whose rows an output holds. What is
//! masked of an output follows from this ([`super::masked`]), whatever the
//! cells and their connections have been changed to since.

use std::sync::Arc;

use serde_json::Value;
use sqlly_core::ResultColumn;
use sqlly_services::masking::identifiers_on;
use sqlly_services::notebook::cells::assertion::AssertionCellSpec;
use sqlly_services::notebook::cells::entity_detail::{EntityDetailSpec, EntitySource};
use sqlly_services::notebook::origin::{MAX_BYTES, MAX_CELLS, MAX_DEPTH, Origin};
use sqlly_services::notebook::{Cell, CellKind, CellOutput, ConnectionIdentity, ParamType};

use super::connection::ConnectionChoice;
use super::masked::cells_read;
use super::view::NotebookView;
use crate::connection::ConnectionStore;

/// A cell as its run found it.
pub(super) struct Started {
    pub(super) run_id: String,
    pub(super) cell: Arc<Cell>,
    pub(super) origin: Origin,
    /// The connection it runs on.
    pub(super) choice: Option<ConnectionChoice>,
}

/// How much more an origin may hold.
struct Room {
    cells: usize,
    bytes: usize,
}

impl Room {
    fn take(&mut self, (cells, bytes): (usize, usize)) -> bool {
        if cells > self.cells || bytes > self.bytes {
            return false;
        }
        self.cells -= cells;
        self.bytes -= bytes;
        true
    }
}

fn named(names: &[String]) -> Vec<ResultColumn> {
    let column = |name: &String| ResultColumn {
        name: name.clone(),
        data_type: String::new(),
        nullable: true,
    };
    names.iter().map(column).collect()
}

impl NotebookView {
    pub(super) fn started_now(&self, id: &str, run_id: String) -> Option<Started> {
        Some(Started {
            run_id,
            cell: Arc::new(self.doc.model().cell(id)?.clone()),
            origin: self.origin_now(id)?,
            choice: self.cell_connection(id).0,
        })
    }

    /// What cell `id` would make an output from if it ran now.
    pub(super) fn origin_now(&self, id: &str) -> Option<Origin> {
        let mut room = Room {
            cells: MAX_CELLS,
            bytes: MAX_BYTES,
        };
        let cell = self.doc.model().cell(id)?;
        Some(self.origin_of(cell, &[], &mut Vec::new(), &mut room))
    }

    /// `wanted` are the names in the SQL of the cells in `above`, which read
    /// this one: any of them can be a column of it.
    fn origin_of(
        &self,
        cell: &Cell,
        wanted: &[String],
        above: &mut Vec<String>,
        room: &mut Room,
    ) -> Origin {
        let id = cell.id.as_str();
        let mut origin = Origin::of(cell);
        if !room.take(origin.size()) {
            return Origin::unknown(cell, named(wanted), None);
        }
        let mut names = wanted.to_vec();
        if cell.kind == CellKind::Sql {
            origin.engine = Some(if self.doc.targets_local(id) {
                sqlly_core::DatabaseType::DuckDb
            } else {
                self.doc.database_type_for(id)
            });
            for name in identifiers_on(origin.engine, &cell.source) {
                if !names.contains(&name) {
                    names.push(name);
                }
            }
            let choice = self.cell_connection(id).0;
            origin.connection_id = choice.and_then(|c| uuid::Uuid::parse_str(&c.profile_id).ok());
            origin.identity = self.doc.identity_for_cell(id);
            let values = self.doc.model().parameters.iter();
            origin.value_parameters = values
                .filter(|p| !matches!(p.ty, ParamType::Identifier { .. }))
                .map(|p| p.name.clone())
                .collect();
        }
        origin.columns = named(&names);
        above.push(cell.id.clone());
        for input in self.cells_read_by(cell) {
            if above.contains(&input) {
                continue;
            }
            let Some(input) = self.doc.model().cell(&input) else {
                continue;
            };
            origin
                .inputs
                .push(self.input_origin(cell, input, &names, above, room));
        }
        above.pop();
        origin
    }

    /// What cell `reader` reads of `input`: its output, or, when a query on a
    /// connection reads another query, the text of that one.
    fn input_origin(
        &self,
        reader: &Cell,
        input: &Cell,
        names: &[String],
        above: &mut Vec<String>,
        room: &mut Room,
    ) -> Origin {
        let output = self.outputs.get(&input.id);
        let output = output.or_else(|| {
            let output = self.analysis.outputs.get(&input.id);
            output.map(|output| Arc::new(output.clone()))
        });
        let is_sql = |cell: &Cell| cell.kind == CellKind::Sql;
        let by_text = is_sql(reader) && is_sql(input) && !self.doc.targets_local(&reader.id);
        if let Some(output) = &output
            && !by_text
        {
            let ran = output.provenance.origin.as_deref();
            let ran =
                ran.filter(|ran| above.len() + ran.depth() <= MAX_DEPTH && room.take(ran.size()));
            return ran.cloned().unwrap_or_else(|| {
                let run_id = Some(output.run_id.clone());
                Origin::unknown(input, output.columns.clone(), run_id)
            });
        }
        if above.len() >= MAX_DEPTH {
            return Origin::unknown(input, named(names), None);
        }
        let now = self.origin_of(input, names, above, room);
        // Its last run tells the columns when it ran with the same text.
        let ran = output.and_then(|output| output.provenance.origin.clone());
        match ran {
            Some(ran) if ran.same_text(&now) => (*ran).clone(),
            _ => now,
        }
    }

    /// The cells that a run of `cell` reads.
    fn cells_read_by(&self, cell: &Cell) -> Vec<String> {
        let model = self.doc.model();
        if cell.kind == CellKind::Sql {
            let (dialects, local) = (self.doc.dialects(), self.doc.targets_local(&cell.id));
            return cells_read(&self.doc, cell, &dialects, local)
                .into_iter()
                .collect();
        }
        let mut read = self.doc.dependencies(&cell.id);
        let baseline = cell.spec.get("baseline").and_then(Value::as_str);
        let mut tokens = cell.spec_inputs();
        tokens.extend(baseline.map(str::to_string));
        if cell.kind == CellKind::EntityDetail
            && let EntitySource::Row { cell, .. } = EntityDetailSpec::from_spec(&cell.spec).source
        {
            tokens.push(cell);
        }
        if cell.kind == CellKind::Assertion {
            tokens.extend(AssertionCellSpec::from_spec(&cell.spec).parents());
        }
        read.extend(tokens.iter().filter_map(|token| self.resolve_cell(token)));
        if cell.kind == CellKind::Scalar {
            let formula = cell.source.to_lowercase();
            let mentioned = |other: &&Cell| {
                let mut names = [other.relation_name(), &other.id].into_iter();
                names.any(|name| !name.is_empty() && formula.contains(&name.to_lowercase()))
            };
            let mentioned = model.cells.iter().filter(mentioned);
            read.extend(mentioned.map(|other| other.id.clone()));
        }
        let mut seen = std::collections::HashSet::new();
        read.retain(|id| *id != cell.id && seen.insert(id.clone()));
        read
    }

    /// `output` of cell `id` with what its run `run_id` made it from; of the
    /// cell's latest run when that is `None`.
    pub(super) fn with_origin(
        &self,
        id: &str,
        run_id: Option<&str>,
        mut output: CellOutput,
    ) -> CellOutput {
        let started = self.outputs.masks.started(id);
        let started = started.filter(|s| run_id.is_none_or(|run_id| s.run_id == run_id));
        if output.run_id.is_empty()
            && let Some(run_id) = run_id.or(started.as_ref().map(|s| s.run_id.as_str()))
        {
            output.run_id = run_id.to_string();
        }
        match started {
            Some(started) => made_from(started.origin.clone(), output),
            None => self.with_origin_now(id, output),
        }
    }

    /// `output` as one that cell `id` makes the way it is now.
    pub(super) fn with_origin_now(&self, id: &str, output: CellOutput) -> CellOutput {
        match self.origin_now(id) {
            Some(origin) => made_from(origin, output),
            None => output,
        }
    }

    /// `output` as one made from what analysis cell `id` shows.
    pub(super) fn with_origin_of_shown(&self, id: &str, output: CellOutput) -> CellOutput {
        match self.analysis.made.get(id) {
            Some(made) => made_from(made.origin.clone(), output),
            None => self.with_origin_now(id, output),
        }
    }

    /// An output that analysis cell `id` made in the run it is in.
    pub(super) fn analysis_output(&self, id: &str, output: CellOutput) -> CellOutput {
        let run_id = self.cells.get(id).and_then(|rt| rt.run_id.clone());
        self.with_origin(id, run_id.as_deref(), output)
    }
}

fn made_from(mut origin: Origin, mut output: CellOutput) -> CellOutput {
    origin.columns.clone_from(&output.columns);
    origin.run_id = Some(output.run_id.clone());
    if origin.kind == CellKind::Sql {
        origin.engine = output.provenance.engine;
        origin.connection_id = output.provenance.connection_id;
    }
    output.provenance.origin = Some(Arc::new(origin));
    output
}

/// Rows of a connection that the cell did not start on: nobody's to keep.
#[derive(Debug)]
pub(super) struct NotTheirs;

/// Whose rows `output` holds: those of who the cell ran as when it started,
/// or of `now` when that was not noted.
pub(super) fn owner_of(
    output: &CellOutput,
    now: Option<ConnectionIdentity>,
) -> Result<Option<ConnectionIdentity>, NotTheirs> {
    let origin = output.provenance.origin.as_ref();
    let origin = origin.filter(|origin| origin.kind == CellKind::Sql);
    let owner = match origin {
        Some(origin) => origin.identity.clone(),
        None => now,
    };
    // A local query's workspace is not one of the user's connections.
    let from = output.provenance.connection_id;
    let from = from.filter(|id| ConnectionStore::global().get(*id).is_some());
    match (&owner, from) {
        (Some(owner), Some(from)) if owner.profile_id != from.to_string() => Err(NotTheirs),
        _ => Ok(owner),
    }
}
