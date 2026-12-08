//! [`StudioTarget`]: the engine a Studio query is compiled for, and the
//! capability flags that decide which features light up (spec §5.1, G02,
//! G03). Capabilities are detected, never assumed from the product name.

use serde::{Deserialize, Serialize};
use sqlly_lang::graph::{GraphDialect, GraphEngineProfile};
use sqlly_lang::sqlmodel::{DatabaseType, Dialect};

/// What one connected server can do for the Studio.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StudioCapabilities {
    /// Native graph dialects available, most preferred first.
    pub native: Vec<GraphDialect>,
    /// SQL Server 2019+ `SHORTEST_PATH`.
    pub sqlserver_shortest_path: bool,
    /// SQL Server 2019+ edge constraints (`sys.edge_constraints`).
    pub sqlserver_edge_constraints: bool,
    /// SQL/PGQ path quantifiers (`-[e]->{1,4}`) are accepted. PostgreSQL
    /// 19beta3 rejects them; Oracle 23ai and DuckPGQ accept them.
    pub pgq_quantifiers: bool,
    /// SQL/PGQ `ANY SHORTEST` / DuckPGQ `ANY SHORTEST`.
    pub pgq_shortest: bool,
    /// Recursive CTEs, for bounded traversal and paths without native graph
    /// support.
    pub recursive_cte: bool,
    /// The query service binds parameters for this engine. When false,
    /// values are rendered as escaped literals (still never concatenated
    /// from free text; see `compile::render_literal`).
    pub bound_parameters: bool,
    /// The connection may write (connection safety settings allow it and the
    /// user enabled Studio write mode). Read-only is the default (§13).
    pub writes_enabled: bool,
}

impl StudioCapabilities {
    /// Defaults for an engine from its resolved graph profile.
    pub fn from_profile(db: DatabaseType, profile: &GraphEngineProfile) -> Self {
        let native = profile.dialects.clone();
        let has = |d: GraphDialect| native.contains(&d);
        Self {
            sqlserver_shortest_path: has(GraphDialect::SqlServer) && profile.shortest_path,
            sqlserver_edge_constraints: has(GraphDialect::SqlServer) && profile.shortest_path,
            pgq_quantifiers: has(GraphDialect::OraclePgq) || has(GraphDialect::DuckPgq),
            pgq_shortest: has(GraphDialect::DuckPgq),
            recursive_cte: profile.cte_fallback || engine_has_recursive_cte(db),
            bound_parameters: false,
            writes_enabled: false,
            native,
        }
    }
}

/// Engines whose SQL supports `WITH RECURSIVE` (or SQL Server/Oracle
/// recursive CTE syntax). Access has none.
pub fn engine_has_recursive_cte(db: DatabaseType) -> bool {
    !matches!(
        db,
        DatabaseType::Access | DatabaseType::Redis | DatabaseType::Valkey
    )
}

/// The engine a query is compiled for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StudioTarget {
    pub db: DatabaseType,
    /// Version text as reported, for diagnostics.
    pub server_version: Option<String>,
    pub caps: StudioCapabilities,
}

impl StudioTarget {
    pub fn new(db: DatabaseType, caps: StudioCapabilities) -> Self {
        Self {
            db,
            server_version: None,
            caps,
        }
    }

    pub fn family(&self) -> Dialect {
        self.db.family()
    }

    pub fn has_native(&self, d: GraphDialect) -> bool {
        self.caps.native.contains(&d)
    }
}
