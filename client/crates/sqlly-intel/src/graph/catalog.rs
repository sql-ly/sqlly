//! [`GraphCatalog`]: how an engine lists its property graphs.
//!
//! Catalog loading is pure: an engine says which queries (or, for FalkorDB,
//! commands) to run, the caller runs them through whatever executor the
//! build has (native drivers on desktop, the browser executors on wasm), and
//! hands the result sets back to [`GraphCatalog::parse_graphs`]. That keeps
//! every engine's catalog logic unit-testable with canned rows and usable
//! from both builds.

use serde::{Deserialize, Serialize};
use sqlly_core::event::{CellValue, ResultColumn};
use sqlly_lang::graph::PropertyGraph;

/// One catalog query in the engine's own language.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogQuery {
    /// Stable id the parser uses to find this query's result.
    pub id: String,
    pub text: String,
}

impl CatalogQuery {
    pub fn new(id: &str, text: impl Into<String>) -> Self {
        Self {
            id: id.to_string(),
            text: text.into(),
        }
    }
}

/// The result of one [`CatalogQuery`].
#[derive(Debug, Clone, Copy)]
pub struct CatalogResult<'a> {
    pub id: &'a str,
    pub columns: &'a [ResultColumn],
    pub rows: &'a [Vec<CellValue>],
}

impl<'a> CatalogResult<'a> {
    pub fn column(&self, name: &str) -> Option<usize> {
        self.columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(name))
    }

    /// Cell text by column name (numbers/bools rendered, null → None).
    pub fn text(&self, row: &[CellValue], name: &str) -> Option<String> {
        cell_text(row.get(self.column(name)?)?)
    }

    pub fn flag(&self, row: &[CellValue], name: &str) -> bool {
        match self.column(name).and_then(|i| row.get(i)) {
            Some(CellValue::Bool(b)) => *b,
            Some(CellValue::I64(n)) => *n != 0,
            Some(CellValue::String(s)) => {
                matches!(
                    s.to_ascii_lowercase().as_str(),
                    "1" | "t" | "true" | "y" | "yes"
                )
            }
            _ => false,
        }
    }
}

pub fn cell_text(cell: &CellValue) -> Option<String> {
    match cell {
        CellValue::Null => None,
        CellValue::Bool(b) => Some(b.to_string()),
        CellValue::I64(n) => Some(n.to_string()),
        CellValue::F64(f) => Some(f.to_string()),
        CellValue::String(s) => Some(s.clone()),
        CellValue::Bytes(b) => Some(String::from_utf8_lossy(b).into_owned()),
    }
}

/// Find a result by query id.
pub fn result_by_id<'a>(
    results: &'a [CatalogResult<'a>],
    id: &str,
) -> Option<&'a CatalogResult<'a>> {
    results.iter().find(|r| r.id == id)
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GraphCatalogError {
    #[error("catalog result `{0}` is missing")]
    MissingResult(String),
    #[error("catalog result is malformed: {0}")]
    Malformed(String),
}

/// Catalog access for one graph target. Defaults: no graphs.
pub trait GraphCatalog: Send + Sync {
    /// Queries that detect the server version and installed graph
    /// extensions/modules (feeds `sqlly_lang::graph::resolve_graph_profile`).
    fn probe_queries(&self) -> Vec<CatalogQuery> {
        Vec::new()
    }

    /// Queries whose results [`GraphCatalog::parse_graphs`] turns into graphs.
    fn list_graphs_queries(&self) -> Vec<CatalogQuery> {
        Vec::new()
    }

    fn parse_graphs(
        &self,
        _results: &[CatalogResult<'_>],
    ) -> Result<Vec<PropertyGraph>, GraphCatalogError> {
        Ok(Vec::new())
    }

    /// For schemaless engines (AGE, FalkorDB): queries that sample property
    /// names per label of `graph`, and how to fold them back in.
    fn sample_properties_queries(&self, _graph: &PropertyGraph) -> Vec<CatalogQuery> {
        Vec::new()
    }

    fn apply_property_samples(
        &self,
        _graph: &mut PropertyGraph,
        _results: &[CatalogResult<'_>],
    ) -> Result<(), GraphCatalogError> {
        Ok(())
    }
}
