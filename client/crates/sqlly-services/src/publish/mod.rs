//! A notebook as a report people open without a SQL client.
//!
//! [`build::build`] is the only way rows get into a report. It starts empty
//! and copies in the cells and columns the author listed, after the masking
//! rules, so what is not listed, hidden, masked or untraceable is never in the
//! page: not in its text, not in its data. [`build::Manifest`] is made from
//! the same model the page is made from, so the preview cannot differ from
//! the file.
//!
//! - [`spec`]: the author's choices, saved beside the notebook.
//! - [`trace`]: which columns of a cell's result must be held back.
//! - [`takeaway`]: the sentence beside a result, by fixed rules.
//! - [`page`]: the HTML file, its one script and its Content-Security-Policy.
//! - [`live`]: the package a team server runs again for each viewer.

pub mod build;
pub mod labels;
pub mod live;
pub mod page;
pub mod spec;
pub mod takeaway;
pub mod trace;

#[cfg(test)]
mod tests;

pub use build::{BuildInput, Held, HeldReason, Manifest, Published, build};
pub use labels::PublishLabels;
pub use spec::{CellChoice, Layout, PublishSpec, SpecError, Takeaway};
