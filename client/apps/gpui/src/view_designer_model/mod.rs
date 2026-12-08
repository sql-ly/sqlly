//! Visual view designer model: read a view's SELECT into the query
//! builder's state, and script the CREATE / ALTER that saves it.
//!
//! No gpui. The builder overlay owns the UI; this module only reads and
//! writes SQL text and never executes anything.

mod ddl;
mod lex;
mod parse;
#[cfg(test)]
mod tests;

pub use ddl::{
    ViewSaveMode, recreate_offered, view_ddl, view_designer_supported, view_recreate_ddl,
    with_create_options,
};
pub use parse::{Unsupported, ViewDefinition, parse_view_definition};
