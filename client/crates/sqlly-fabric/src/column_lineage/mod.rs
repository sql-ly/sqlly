//! Column-level lineage and impact analysis for Fabric.
//!
//! [`build::build`] reads item definitions into one [`graph::ColumnGraph`];
//! [`impact`] answers questions about it and [`export`] writes it out.
//! Every link says how it is known, and whatever could not be followed is
//! kept as an unknown rather than guessed.

pub mod build;
#[cfg(test)]
mod code_tests;
pub mod export;
pub mod graph;
pub mod hide;
pub mod impact;
mod keys;
mod lit;
pub mod load;
pub mod mentions;
mod mlang;
#[cfg(test)]
mod moved_tests;
mod net;
#[cfg(test)]
mod net_tests;
pub mod openlineage;
mod pipeline;
#[cfg(test)]
mod place_tests;
mod pyast;
mod pyspark;
#[cfg(test)]
mod random_tests;
pub mod relation;
mod remarks;
#[cfg(test)]
mod review_tests;
pub mod sample;
mod scope;
mod semantic;
mod sql;
#[cfg(test)]
mod sql_tests;
#[cfg(test)]
mod testkit;
