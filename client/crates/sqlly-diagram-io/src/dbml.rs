//! DBML codec: parse DBML text into canonical `sqlly-diagram-model` types
//! and emit DBML from them, with a hand-rolled bounded grammar (no external
//! crate — sqlparser has no DBML support).
//!
//! Owned by the io-codecs wave; foundation owns `lib.rs`, `container.rs`,
//! `json.rs` and `svg.rs` — do not edit those.
//!
//! # Contract (`CONTRACTS.md` → `sqlly-diagram-io`)
//!
//! - Own bounded grammar (lexer + recursive-descent parser here, not in any
//!   dependency), **line/col diagnostics on every rejection**, decode into
//!   `sqlly-diagram-model` types, deterministic emission. Unknown or
//!   unsupported constructs produce explicit diagnostics — never silent
//!   skips.
//! - No SQL is ever executed; DBML is a design interchange text.
//!
//! # Supported subset (Spec §10)
//!
//! `Project` (name, `database_type`, `Note`, preserved extra settings),
//! `Table` (schema-qualified names, aliases, header notes, fields with
//! `pk`/`not null`/`null`/`unique`/`increment`/`default:`/`note:`/`ref:`/
//! `db_type:` settings, multiword and parameterized types), `Ref` (all four
//! operators, composite columns, `delete:`/`update:` actions, names),
//! `Enum` (values with notes), `TableGroup` (with optional color) and
//! top-level `Note`. `//` and `/* */` comments are skipped.
//!
//! # Module layout
//!
//! Public API here; lexer, grammar and emitter are submodules.

#[path = "dbml/emit.rs"]
mod emit;
#[path = "dbml/grammar.rs"]
mod grammar;
#[path = "dbml/lexer.rs"]
mod lexer;
#[path = "dbml/sync.rs"]
mod sync;

pub use self::emit::{DbmlEmission, emit_dbml};
pub use self::grammar::{DEFAULT_MAX_DBML_BYTES, DbmlImport, import_dbml, import_dbml_with_limit};
pub use self::sync::{DbmlSyncDiff, DbmlSyncResult, sync_dbml, sync_dbml_with_ids};

use crate::sql::DiagnosticSeverity;

/// One DBML codec finding: severity, stable code (snake_case, matching the
/// model's `codes` style), a human message and the 1-based source position
/// (`(0, 0)` when there is no position).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct DbmlDiagnostic {
    /// How severe the finding is.
    pub severity: DiagnosticSeverity,
    /// Stable machine-readable code (e.g. `"dbml_parse_error"`).
    pub code: &'static str,
    /// Human-readable explanation, safe to show in the UI.
    pub message: String,
    /// 1-based line in the source text, `0` when unknown.
    pub line: u32,
    /// 1-based column in the source text, `0` when unknown.
    pub column: u32,
}

impl DbmlDiagnostic {
    pub(crate) fn new(
        severity: DiagnosticSeverity,
        code: &'static str,
        message: impl Into<String>,
        line: u32,
        column: u32,
    ) -> Self {
        Self {
            severity,
            code,
            message: message.into(),
            line,
            column,
        }
    }
}

/// Extension namespace used by the DBML codec for data the model has no
/// first-class field for (table aliases, project settings, group colors).
/// Entries are bounded by the model's own `ExtensionBag` limits.
pub const DBML_EXTENSION_NAMESPACE: &str = "io.sqlly.dbml";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostics_carry_positions() {
        let d = DbmlDiagnostic::new(DiagnosticSeverity::Error, "dbml_parse_error", "boom", 3, 7);
        assert_eq!((d.line, d.column), (3, 7));
    }
}
