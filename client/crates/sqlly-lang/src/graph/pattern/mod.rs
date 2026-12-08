//! Path patterns: one AST ([`ast`]), three front-ends (SQL/PGQ and Cypher in
//! [`parser`], SQL Server `MATCH` in [`sqlserver`]) and a renderer back to
//! any of them ([`render`]).
//!
//! ```text
//! SQL/PGQ     (a IS Person)-[e IS Knows]->{1,3}(b IS Person)
//! Cypher      (a:Person)-[e:Knows*1..3]->(b:Person)
//! SQL Server  MATCH(SHORTEST_PATH(a(-(e)->b){1,3}))      -- labels from FROM
//! ```
//!
//! All three parse into [`GraphPattern`]. Parsers never panic and always
//! return a (possibly partial) pattern plus [`PatternError`]s, so the editor
//! can run them on half-typed text.

pub mod ast;
pub mod lexer;
pub mod parser;
pub mod render;
pub mod sqlserver;

pub use ast::*;
pub use parser::{
    MAX_NESTING, PatternError, PatternErrorKind, PatternParse, parse_cypher_pattern, parse_pattern,
    parse_pgq_pattern,
};
pub use render::{RenderWarning, Rendered, render_label_expr_pgq, render_pattern};
pub use sqlserver::parse_sqlserver_match;

#[cfg(test)]
mod tests;
