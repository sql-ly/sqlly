//! Masked Copy: a smaller development copy of a database with the personal
//! data replaced on the way.
//!
//! The pieces, in the order a run uses them:
//! - [`schema`]: what the database looks like (columns, keys, relationships);
//! - [`plan`]: the saved, reviewable plan file and its checks;
//! - [`suggest`]: first-guess masking rules from names and sampled values;
//! - [`select`]: which rows to copy, following relationships;
//! - [`mask`]: keyed, repeatable masking of one value;
//! - [`write`]: load order and per-engine statements, to a database or a file;
//! - [`leak`]: looking for original sensitive values in the result;
//! - [`run`]: the whole thing, with progress and cancellation.
//!
//! The output is pseudonymised, not anonymous: anyone holding the secret can
//! recompute the masks.

pub mod engine;
pub mod leak;
pub mod mask;
mod messages;
mod names;
pub mod parts;
pub mod plan;
mod referring;
mod rights;
pub mod run;
pub mod schema;
pub mod select;
pub mod session;
pub mod suggest;
mod unfinished;
pub mod write;

pub use engine::CopyEngine;
pub use leak::{LeakFinding, LeakReport};
pub use mask::{MaskKey, SecretError};
pub use plan::{
    AcceptedPoint, ColumnRule, CopyPlan, MaskKind, Problem, RowMode, Severity, TablePlan,
};
pub use run::{
    CopyCancel, CopyEvent, CopyOutcome, CopyRequest, CopyTarget, CountReport, FieldNames,
    Inspection, PreviewRow, TableCount, TablePreview, check_connection, check_target, count_rows,
    inspect, load_schema, preview, run_copy,
};
pub use schema::{Column, DatabaseSchema, Relationship, Table, TableId, TypeClass};
pub use suggest::Suggestion;
pub use unfinished::delete_unfinished_scripts;
