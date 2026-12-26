//! Proving that a migration copied the data: whole-database comparison
//! across engines, with a canonical encoding, bounded memory, resume and a
//! sign-off report.

pub mod canon;
pub mod catalog;
#[cfg(not(target_arch = "wasm32"))]
pub mod checkpoint;
pub mod digest;
pub mod doubt;
pub mod edit;
pub mod hide;
pub mod hints;
pub mod mapping;
pub mod plan;
#[cfg(not(target_arch = "wasm32"))]
pub mod reader;
pub mod render;
pub mod report;
pub mod rules;
#[cfg(not(target_arch = "wasm32"))]
pub mod run;
pub mod sql;
pub mod structure;
pub mod types;
pub mod words;

#[cfg(all(test, not(target_arch = "wasm32")))]
mod run_tests;

#[cfg(test)]
mod doubt_tests;
