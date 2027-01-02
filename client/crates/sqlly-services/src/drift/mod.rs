//! Drift Guard and Migration Preflight: a schema baseline kept in a
//! repository, what a live database has that it has not, the script that
//! settles the difference, and a check of migration files before they run.

pub mod baseline;
pub mod check;
pub mod collect;
pub mod compare;
pub mod reason;
pub mod reconcile;
pub mod report;
