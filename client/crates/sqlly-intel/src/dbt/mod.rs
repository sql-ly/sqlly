//! dbt project support: find and load a dbt project, resolve `ref()` /
//! `source()` / `this` to relations, give the editor's analyzers a plain
//! SQL view of a model, and compile a model to runnable SQL.
//!
//! Nothing here runs for files outside a dbt project, and every text pass
//! starts with the cheap [`template::has_jinja`] gate, so plain SQL never
//! pays for it.

pub mod analysis;
pub mod project;
pub mod render;
pub mod template;

pub use analysis::{
    CompiledModel, DbtCall, JinjaCompletion, JinjaCompletionKind, analysis_text, call_at,
    compile_model, completion_context,
};
pub use project::{
    DbtNode, DbtProject, DbtSourceTable, DbtTarget, LoadOptions, NodeKind, Relation,
    find_project_root, fingerprint_of,
};
pub use render::{RenderContext, RenderError, Value, render};

#[cfg(test)]
mod tests;
