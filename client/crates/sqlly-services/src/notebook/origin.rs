//! What a cell output was made from: the cell's text and settings as they ran,
//! and the same for every cell it read. An edit since then changes the cell,
//! not the values it returned, so what is masked of an older output is worked
//! out from this.
//!
//! It holds SQL, so it is never written with the output itself (into run
//! records, notebook files or exports), only by the encrypted cache.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlly_core::{DatabaseType, ResultColumn};

use super::document::{Cell, CellKind, ExecutionPolicy};
use super::fingerprint::ConnectionIdentity;

/// Cells and bytes of text that one origin may hold, and how many cells may
/// read each other in a row (JSON is read back up to a certain depth).
pub const MAX_CELLS: usize = 200;
pub const MAX_BYTES: usize = 512 * 1024;
pub const MAX_DEPTH: usize = 30;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Origin {
    pub cell_id: String,
    pub name: Option<String>,
    pub kind: CellKind,
    pub source: String,
    pub spec: Value,
    /// The columns the cell returned, or every name they could have when
    /// `run_id` is `None`.
    pub columns: Vec<ResultColumn>,
    /// The run whose output was read. `None` when the cell's text was used,
    /// not an output of it.
    pub run_id: Option<String>,
    /// The engine that ran it, when that is known.
    pub engine: Option<DatabaseType>,
    /// The connection the rows came from, when it is known to be one.
    pub connection_id: Option<uuid::Uuid>,
    /// Who the query ran as.
    pub identity: Option<ConnectionIdentity>,
    /// The parameters that stand for a value, not for a name in the SQL.
    pub value_parameters: Vec<String>,
    /// Whether the rest says what the output was made from.
    pub known: bool,
    pub inputs: Vec<Origin>,
}

impl Eq for Origin {}

impl Origin {
    /// `cell` as it is now, without inputs.
    pub fn of(cell: &Cell) -> Self {
        use CellKind::*;
        let keeps_source = matches!(cell.kind, Sql | Scalar);
        let keeps_spec = matches!(
            cell.kind,
            Scalar
                | Transform
                | Chart
                | Table
                | Pivot
                | Kpi
                | EntityDetail
                | Profile
                | Assertion
                | Diff
        );
        Self {
            cell_id: cell.id.clone(),
            name: cell.name.clone(),
            kind: cell.kind.clone(),
            source: match keeps_source {
                true => cell.source.clone(),
                false => String::new(),
            },
            spec: match keeps_spec {
                true => cell.spec.clone(),
                false => Value::Null,
            },
            columns: Vec::new(),
            run_id: None,
            engine: None,
            connection_id: None,
            identity: None,
            value_parameters: Vec::new(),
            known: true,
            inputs: Vec::new(),
        }
    }

    /// An output of `cell` that nothing is known of but its columns.
    pub fn unknown(cell: &Cell, columns: Vec<ResultColumn>, run_id: Option<String>) -> Self {
        Self {
            source: String::new(),
            spec: Value::Null,
            columns,
            run_id,
            known: false,
            ..Self::of(cell)
        }
    }

    /// See [`Provenance::naming_engine`](super::output::Provenance::naming_engine).
    pub fn naming_engine(&self) -> Option<DatabaseType> {
        self.engine
            .or_else(|| super::output::naming_engine(self.inputs.iter().map(Self::naming_engine)))
    }

    /// The cell that made the output.
    pub fn cell(&self) -> Cell {
        let mut cell = Cell::new(
            self.cell_id.clone(),
            self.kind.clone(),
            ExecutionPolicy::default(),
        );
        cell.name = self.name.clone();
        cell.source = self.source.clone();
        cell.spec = self.spec.clone();
        cell
    }

    /// Whether `other` was made from the same text, down to the last input.
    pub fn same_text(&self, other: &Self) -> bool {
        self.known
            && other.known
            && self.cell_id == other.cell_id
            && self.name == other.name
            && self.kind == other.kind
            && self.source == other.source
            && self.spec == other.spec
            && self.value_parameters == other.value_parameters
            && self.inputs.len() == other.inputs.len()
            && self
                .inputs
                .iter()
                .zip(&other.inputs)
                .all(|(a, b)| a.same_text(b))
    }

    /// Whether this, or anything it was made from, is not known.
    pub fn has_unknown(&self) -> bool {
        !self.known || self.inputs.iter().any(Self::has_unknown)
    }

    /// The cells it holds, and the bytes of their text.
    pub fn size(&self) -> (usize, usize) {
        let own = self.source.len() + self.spec.to_string().len();
        self.inputs
            .iter()
            .map(Self::size)
            .fold((1, own), |(cells, bytes), (c, b)| (cells + c, bytes + b))
    }

    /// How many cells read each other in a row, this one included.
    pub fn depth(&self) -> usize {
        1 + self.inputs.iter().map(Self::depth).max().unwrap_or(0)
    }
}
