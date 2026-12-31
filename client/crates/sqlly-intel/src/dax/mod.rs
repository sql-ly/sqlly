//! DAX IntelliSense: completion, hover, signature help, checks and syntax
//! highlighting for semantic model tabs.
//!
//! Like KQL (`crate::kql`) this is a provider of its own over the shared
//! `CompletionItem` / `HoverInfo` / `SignatureHelp` types, reading the script
//! through `sqlly_lang::dax`. Tokens and diagnostics use the KQL module's
//! types, which the editor already knows how to draw.

mod analysis;
mod complete;
mod diagnostics;
mod functions;
mod hover;
mod schema;
mod syntax;

pub use complete::{DaxCompletion, complete};
pub use diagnostics::diagnostics;
pub use functions::{function, functions};
pub use hover::{hover_at, signature_help_at};
pub use schema::{DaxColumn, DaxSchema, DaxTable, schema_from_model};
pub use syntax::{classify_line, line_states};

/// The byte range of the query around `cursor`, for Run Statement and the
/// statement highlight.
pub fn statement_range_at(text: &str, cursor: usize) -> Option<(usize, usize)> {
    sqlly_lang::dax::query_at(text, cursor).map(|q| (q.start, q.end))
}

#[cfg(test)]
mod tests;
