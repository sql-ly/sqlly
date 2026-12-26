//! Oracle script analysis for the editor: advice as you type, and the binds a
//! run asks for. It reads Oracle's own quoting and `/` rules through the
//! dialect-aware lexer, so it lives outside `query`, whose safety surfaces may
//! not (ADR-016). Nothing here decides whether a statement is safe to run.

pub mod binds;
pub mod lint;
pub mod scope;
