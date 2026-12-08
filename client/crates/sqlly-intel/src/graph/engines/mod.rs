//! One module per graph target. Each defines a unit struct implementing
//! [`super::GraphCatalog`] and [`super::GraphSqlGen`]; the registry in
//! [`super::registry`] is the only place that names them.
//!
//! Engine slices (feature 17 plus the engine half of 6, 7, 11, 19, 20) own
//! exactly their file here, their live-test file under
//! `crates/sqlly-engines/tests/graph_<engine>_live.rs`, and their native
//! module under `crates/sqlly-engines/src/<engine>/graph.rs`.

pub mod cte_fallback;
pub mod duckpgq;
pub mod falkordb;
pub mod oracle_pgq;
pub mod pg_age;
pub mod pg_pgq;
pub mod sqlserver;
