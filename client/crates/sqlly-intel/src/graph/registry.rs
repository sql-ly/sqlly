//! The registration slot: the one place that maps a [`GraphTarget`] to its
//! engine implementation. Engine slices replace nothing here; they fill in
//! their own struct in [`super::engines`].

use super::catalog::GraphCatalog;
use super::engines::{
    cte_fallback, duckpgq::DuckPgqGraph, falkordb::FalkorDbGraph, oracle_pgq::OraclePgqGraph,
    pg_age::AgeGraph, pg_pgq::PgPgqGraph, sqlserver::SqlServerGraph,
};
use super::sqlgen::GraphSqlGen;
use super::target::GraphTarget;
use sqlly_lang::graph::GraphDialect;

/// Catalog + SQL generation for one target.
pub trait GraphEngine: GraphCatalog + GraphSqlGen {}

impl<T: GraphCatalog + GraphSqlGen> GraphEngine for T {}

static PG_PGQ: PgPgqGraph = PgPgqGraph;
static PG_AGE: AgeGraph = AgeGraph;
static SQLSERVER: SqlServerGraph = SqlServerGraph;
static ORACLE: OraclePgqGraph = OraclePgqGraph;
static DUCKPGQ: DuckPgqGraph = DuckPgqGraph;
static FALKOR: FalkorDbGraph = FalkorDbGraph;

pub fn graph_engine(target: GraphTarget) -> &'static dyn GraphEngine {
    match target {
        GraphTarget::Native(GraphDialect::PgPgq) => &PG_PGQ,
        GraphTarget::Native(GraphDialect::PgAge) => &PG_AGE,
        GraphTarget::Native(GraphDialect::SqlServer) => &SQLSERVER,
        GraphTarget::Native(GraphDialect::OraclePgq) => &ORACLE,
        GraphTarget::Native(GraphDialect::DuckPgq) => &DUCKPGQ,
        GraphTarget::Native(GraphDialect::FalkorDb) => &FALKOR,
        GraphTarget::Relational(d) => cte_fallback::for_dialect(d),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_lang::sqlmodel::Dialect;

    #[test]
    fn every_target_is_registered_and_reports_itself() {
        let mut targets: Vec<GraphTarget> = GraphDialect::ALL
            .iter()
            .map(|d| GraphTarget::Native(*d))
            .collect();
        targets.extend(Dialect::ALL.iter().map(|d| GraphTarget::Relational(*d)));
        for t in targets {
            assert_eq!(graph_engine(t).target(), t);
        }
    }
}
