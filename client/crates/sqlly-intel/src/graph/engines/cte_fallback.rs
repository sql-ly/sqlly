//! Relational fallback for engines without graph syntax (MySQL, SQLite,
//! libSQL, ClickHouse, and older PostgreSQL/SQL Server/Oracle/DuckDB).
//!
//! The "graph" here is a [`sqlly_lang::graph::PropertyGraph`] inferred from
//! foreign keys (feature 7's generator) over ordinary tables; expand, stats
//! and index advice use the relational trait defaults. Feature 16 lowers
//! path patterns to recursive CTEs in `crate::graph::translate::cte`.

use crate::graph::catalog::GraphCatalog;
use crate::graph::sqlgen::GraphSqlGen;
use crate::graph::target::GraphTarget;
use sqlly_lang::sqlmodel::Dialect;

pub struct CteFallbackGraph(pub Dialect);

static SQLSERVER: CteFallbackGraph = CteFallbackGraph(Dialect::SqlServer);
static POSTGRES: CteFallbackGraph = CteFallbackGraph(Dialect::Postgres);
static MYSQL: CteFallbackGraph = CteFallbackGraph(Dialect::MySql);
static ORACLE: CteFallbackGraph = CteFallbackGraph(Dialect::Oracle);
static SQLITE: CteFallbackGraph = CteFallbackGraph(Dialect::Sqlite);

pub fn for_dialect(d: Dialect) -> &'static CteFallbackGraph {
    match d {
        Dialect::SqlServer => &SQLSERVER,
        Dialect::Postgres => &POSTGRES,
        Dialect::MySql => &MYSQL,
        Dialect::Oracle => &ORACLE,
        Dialect::Sqlite => &SQLITE,
    }
}

impl GraphCatalog for CteFallbackGraph {}

impl GraphSqlGen for CteFallbackGraph {
    fn target(&self) -> GraphTarget {
        GraphTarget::Relational(self.0)
    }
}
