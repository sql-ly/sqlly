//! Local, deterministic T-SQL to KQL translation for a documented subset:
//! single-table or equi-join `SELECT` with `WHERE`, `GROUP BY` / `HAVING`,
//! `ORDER BY`, `TOP` / `LIMIT`, `DISTINCT`, `CASE` and common scalar
//! functions. Anything outside the subset yields `Verdict::Unsupported` with
//! the offending source range and no KQL, never a partial translation.
//! Semantic differences that survive translation (case sensitivity, null
//! handling, dropped qualifiers, join multiplicity) are reported as typed
//! caveats so the UI can localize them.
//!
//! Layout: `lexer` (tokens and the pre-parse scan), `ast` and `parser` (the
//! `SELECT` subset), `expr_emit` (expressions to KQL text), `query_emit`
//! (the pipeline and its clause mappings), `types` (the public result).

mod ast;
mod expr_emit;
mod lexer;
mod parser;
mod query_emit;
#[cfg(test)]
mod tests;
mod types;

pub use types::{
    Caveat, CaveatKind, Mapping, MappingKind, Severity, Span, Translation, UnsupportedKind, Verdict,
};

use lexer::{Tk, prescan, tokenize};
use parser::Parser;
use query_emit::translate_query;

/// Largest input `translate_tsql` reads.
pub const MAX_SQL_BYTES: usize = 256 * 1024;

fn unsupported_translation(found: Vec<(UnsupportedKind, Span)>) -> Translation {
    Translation {
        kql: None,
        verdict: Verdict::Unsupported,
        mappings: Vec::new(),
        caveats: found
            .into_iter()
            .map(|(k, span)| Caveat {
                kind: CaveatKind::Unsupported(k),
                severity: Severity::Error,
                sql_range: span,
            })
            .collect(),
    }
}

/// Translate one T-SQL `SELECT` statement to KQL.
pub fn translate_tsql(sql: &str) -> Translation {
    // The translator runs on the UI thread as the user types; one statement
    // is never this large, so a pasted script or data dump is refused whole.
    if sql.len() > MAX_SQL_BYTES {
        return unsupported_translation(vec![(
            UnsupportedKind::TooComplex,
            Span::new(0, sql.len()),
        )]);
    }
    let toks = tokenize(sql);
    if let Some(t) = toks.iter().find(|t| t.kind == Tk::Unknown) {
        return unsupported_translation(vec![(UnsupportedKind::Syntax, t.span)]);
    }
    let found = prescan(&toks, sql.len());
    if !found.is_empty() {
        return unsupported_translation(found);
    }
    let mut parser = Parser {
        t: &toks,
        p: 0,
        depth: 0,
        len: sql.len(),
    };
    let query = match parser.query() {
        Ok(q) => q,
        Err(e) => return unsupported_translation(vec![e]),
    };
    match translate_query(&query) {
        Err(e) => unsupported_translation(vec![e]),
        Ok((kql, mappings, raw)) => {
            let mut caveats: Vec<Caveat> = Vec::with_capacity(raw.len());
            for c in raw {
                if !caveats
                    .iter()
                    .any(|x| x.kind == c.kind && x.sql_range == c.sql_range)
                {
                    caveats.push(c);
                }
            }
            caveats.sort_by_key(|c| (c.sql_range.start, c.sql_range.end));
            let verdict = if caveats.iter().any(|c| c.severity >= Severity::Warning) {
                Verdict::TranslatedWithCaveats
            } else {
                Verdict::Verified
            };
            Translation {
                kql: Some(kql),
                verdict,
                mappings,
                caveats,
            }
        }
    }
}
