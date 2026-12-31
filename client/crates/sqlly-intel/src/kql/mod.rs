//! KQL (Kusto Query Language) IntelliSense: completion, value completion,
//! hover, signature help, a lightweight lint and syntax highlighting for
//! Kusto tabs.
//!
//! KQL is not a SQL dialect, so like Redis (`crate::redis_complete`) it is a
//! separate provider over the same `CompletionItem` / `HoverInfo` /
//! `SignatureHelp` types the editor already renders. It reads the script
//! through `sqlly_lang::kql` (one lexer, one statement and pipeline splitter
//! shared with the pipeline debugger) and propagates the schema stage by
//! stage so the columns offered are the ones that exist at the caret.
//!
//! - [`KqlLanguageService`] is the seam the editor calls. [`NativeKqlService`]
//!   is the fast in-process provider; a sidecar running the official
//!   Kusto.Language parser can implement the same trait later and replace or
//!   wrap it without touching the editor.
//! - [`complete`] / [`hover_at`] / [`signature_help_at`] / [`diagnostics`]:
//!   the native provider's entry points.
//! - [`classify_line`] / [`line_states`]: highlighting, one line at a time.
//! - [`values`]: the bounded value-sampling request and its cache.
//! - [`feedback`]: what an IntelliSense report from a Kusto tab records.
//! - [`error_fix`]: Kusto service errors mapped to a source range with quick fixes.

mod actions;
mod analysis;
mod complete;
mod diagnostics;
pub mod error_fix;
pub mod feedback;
mod hover;
mod model;
mod rules;
mod schema;
mod symbols;
mod syntax;
mod tsql;
pub mod values;
mod vocabulary;

pub use actions::{KqlCodeAction, KqlCodeActionKind, code_actions};
pub use analysis::{
    ColumnOrigin, CursorContext, ExprSlot, LetBinding, Scope, ScopeColumn, Slot, ValueSlot,
    cursor_context,
};
pub use complete::{
    KqlCompletion, KqlCompletionOptions, MAX_ITEMS, complete, complete_in_context, quote_name,
};
pub use diagnostics::{
    KqlDiagnostic, KqlEdit, KqlQuickFix, KqlSeverity, LARGE_TABLE_ROWS, case_hints, diagnostics,
};
pub use error_fix::{
    ErrorFix, ErrorFixKind, KustoError, KustoErrorKind, MappedKustoError, map_kusto_error,
    parse_kusto_error,
};
pub use feedback::{FeedbackLanguage, KqlCaptureInput, KqlFeedbackContext};
pub use hover::{KqlHover, hover_at, signature_help_at};
pub use model::schema_from_model;
pub use schema::{DynamicPaths, KqlColumn, KqlEntityKind, KqlSchema, KqlTable, KqlType};
pub use symbols::{
    KqlDefinition, KqlReference, KqlReferences, KqlSymbol, KqlSymbolKind, RenameRefusal,
    definition_at, references_at, rename_edits, symbol_at,
};
pub use syntax::{KqlLineState, KqlToken, KqlTokenKind, classify_line, line_states};
pub use values::{
    KqlValueCatalog, KqlValueRequest, REQUEST_DEBOUNCE_MS, SAMPLE_ROWS, SAMPLE_TIMEOUT_SECS,
    SampleFlight, SampleSource, SampledValue, SampledValues, build_value_request, group_digits,
    kql_string_literal, sampled_values_from_rows, value_items,
};
pub use vocabulary::{KeywordDoc, KqlVocabulary, OperatorDoc, vocabulary};

use crate::intellisense::{HoverInfo, SignatureHelp};

/// Whether `line` is a SQLLY grid / pivot / format directive (`-- sqlly …`).
/// The app writes these into every editor, Kusto tabs included, and the
/// Kusto engine sends them as `//` comments, so KQL treats them as comments.
pub fn is_sqlly_directive_line(line: &str) -> bool {
    sqlly_lang::kql::directives::is_directive_line(line)
}

/// `text` as every KQL reader sees it, byte-length preserving so every offset
/// still holds: `-- sqlly` directive lines become `//` comments and invisible
/// characters outside strings become spaces. This is
/// `sqlly_lang::kql::directives::normalize`, the same function the safety
/// classifier and the engine's request body use, so IntelliSense, the policy
/// and the cluster all read one text. Borrowed when there is nothing to change.
pub fn mask_sqlly_directives(text: &str) -> std::borrow::Cow<'_, str> {
    sqlly_lang::kql::directives::normalize(text)
}

/// `text` for the KQL analysis: [`mask_sqlly_directives`], with queries
/// written in T-SQL (see [`sqlly_lang::kql::request::is_tsql`]) blanked out,
/// so none of the KQL rules read them. Byte offsets still hold.
pub fn kql_text(text: &str) -> std::borrow::Cow<'_, str> {
    let masked = mask_sqlly_directives(text);
    if !masked.lines().any(|line| line.trim() == "--") {
        return masked;
    }
    let mut out: Option<String> = None;
    for (start, end) in query_ranges(&masked) {
        if !sqlly_lang::kql::request::is_tsql(&text[start..end]) {
            continue;
        }
        let blank: String = masked[start..end]
            .bytes()
            .map(|b| if b == b'\n' { '\n' } else { ' ' })
            .collect();
        out.get_or_insert_with(|| masked.to_string())
            .replace_range(start..end, &blank);
    }
    out.map_or(masked, std::borrow::Cow::Owned)
}

/// The queries of a script as Run Statement runs them: like
/// [`query_blocks`], but blocks that only make sense together (a `let` and
/// the query after it, a pipeline with a gap in it) are one.
pub use sqlly_lang::kql::queries::{query_range_at, query_ranges};

/// The byte range of the statement around `cursor` (from its first token to
/// the `;` that ends it), for Run Statement and the statement highlight.
pub fn statement_range_at(text: &str, cursor: usize) -> Option<(usize, usize)> {
    let text = &*kql_text(text);
    let p = analysis::parsed(text);
    let st = p
        .statements
        .iter()
        .find(|s| s.region_start <= cursor && cursor <= s.region_end)?;
    Some((p.toks[st.first].start, p.toks[st.last - 1].end))
}

/// The query blocks of a script, as Kusto tools run them: runs of lines
/// separated by blank lines (a blank line inside a multi-line string does
/// not split). Each block is `(start, end)` from its first byte to the end
/// of its last non-blank line; blocks holding only comments are left out.
pub fn query_blocks(text: &str) -> Vec<(usize, usize)> {
    let text = &*mask_sqlly_directives(text);
    let states = line_states(text);
    let mut blocks = Vec::new();
    let mut current: Option<(usize, usize)> = None;
    let mut offset = 0;
    for (i, line) in text.split('\n').enumerate() {
        let inside_string = states.get(i).is_some_and(|s| s.fence.is_some());
        let line_end = offset + line.trim_end_matches('\r').len();
        if line.trim().is_empty() && !inside_string {
            blocks.extend(current.take());
        } else {
            match &mut current {
                Some((_, end)) => *end = line_end,
                None => current = Some((offset, line_end)),
            }
        }
        offset += line.len() + 1;
    }
    blocks.extend(current);
    blocks.retain(|&(start, end)| {
        sqlly_lang::kql::lexer::lex(&text[start..end])
            .iter()
            .any(|t| !t.kind.is_trivia())
    });
    blocks
}

/// The language features a Kusto tab asks for. The editor holds a
/// `dyn KqlLanguageService`, so the provider behind it can change (the native
/// one today, a Kusto.Language sidecar later) without touching the editor.
pub trait KqlLanguageService: Send + Sync {
    fn complete(
        &self,
        text: &str,
        cursor: usize,
        options: KqlCompletionOptions<'_>,
    ) -> KqlCompletion;
    fn hover(
        &self,
        text: &str,
        offset: usize,
        schema: &KqlSchema,
    ) -> Option<(HoverInfo, (usize, usize))>;
    fn signature_help(
        &self,
        text: &str,
        cursor: usize,
        schema: &KqlSchema,
    ) -> Option<SignatureHelp>;
    fn diagnostics(&self, text: &str, schema: &KqlSchema) -> Vec<KqlDiagnostic>;
    /// A short name for the status bar and feedback reports.
    fn name(&self) -> &'static str;
}

/// The in-process provider.
#[derive(Debug, Default, Clone, Copy)]
pub struct NativeKqlService;

impl KqlLanguageService for NativeKqlService {
    fn complete(
        &self,
        text: &str,
        cursor: usize,
        options: KqlCompletionOptions<'_>,
    ) -> KqlCompletion {
        complete(text, cursor, options)
    }

    fn hover(
        &self,
        text: &str,
        offset: usize,
        schema: &KqlSchema,
    ) -> Option<(HoverInfo, (usize, usize))> {
        hover_at(text, offset, schema).map(|(h, span)| (h.into_hover_info(), span))
    }

    fn signature_help(
        &self,
        text: &str,
        cursor: usize,
        schema: &KqlSchema,
    ) -> Option<SignatureHelp> {
        signature_help_at(text, cursor, schema)
    }

    fn diagnostics(&self, text: &str, schema: &KqlSchema) -> Vec<KqlDiagnostic> {
        diagnostics(text, schema)
    }

    fn name(&self) -> &'static str {
        "native"
    }
}

#[cfg(test)]
mod tests;
