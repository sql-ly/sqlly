//! T-SQL AI functions: which ones send data to a model outside the database,
//! and their documentation for completion, hover and signature help.
//!
//! <https://learn.microsoft.com/en-us/fabric/data-warehouse/ai-functions>
//! <https://learn.microsoft.com/en-us/sql/t-sql/functions/ai-generate-embeddings-transact-sql>

use std::sync::OnceLock;

use super::{FabricSurface, Tok, TokKind, tokenize};
use crate::intellisense::builtins::{BuiltinFunction, FunctionParam, FunctionSignature};

/// Functions that call an external model. `AI_GENERATE_CHUNKS` is absent: it
/// splits text inside the engine.
const EXTERNAL_AI_FUNCTIONS: [&str; 8] = [
    "AI_ANALYZE_SENTIMENT",
    "AI_CLASSIFY",
    "AI_EXTRACT",
    "AI_FIX_GRAMMAR",
    "AI_GENERATE_EMBEDDINGS",
    "AI_GENERATE_RESPONSE",
    "AI_SUMMARIZE",
    "AI_TRANSLATE",
];

/// A call that sends data to an external model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExternalAiCall {
    pub function: &'static str,
    pub start: usize,
    pub end: usize,
}

/// Cheap test before scanning: no text without `AI_` can hold a call.
pub fn may_call_external_ai(sql: &str) -> bool {
    sql.as_bytes()
        .windows(3)
        .any(|w| w.eq_ignore_ascii_case(b"AI_"))
}

/// Every external AI call in `sql`, in source order.
pub fn external_ai_calls(sql: &str) -> Vec<ExternalAiCall> {
    if !may_call_external_ai(sql) {
        return Vec::new();
    }
    external_ai_calls_in(&tokenize(sql))
}

pub(super) fn external_ai_calls_in(tokens: &[Tok]) -> Vec<ExternalAiCall> {
    tokens
        .windows(2)
        .enumerate()
        .filter(|(i, pair)| {
            pair[0].kind == TokKind::Word
                && pair[1].kind == TokKind::LParen
                // `dbo.AI_SUMMARIZE(...)` is the user's own function.
                && (*i == 0 || tokens[i - 1].kind != TokKind::Dot)
        })
        .filter_map(|(_, pair)| {
            let function = EXTERNAL_AI_FUNCTIONS
                .iter()
                .copied()
                .find(|name| *name == pair[0].upper)?;
            Some(ExternalAiCall {
                function,
                start: pair[0].start,
                end: pair[0].end,
            })
        })
        .collect()
}

fn param(name: &str, ty: &str, doc: &str) -> FunctionParam {
    FunctionParam {
        name: name.into(),
        ty: ty.into(),
        doc: doc.into(),
        optional: false,
        values: Vec::new(),
    }
}

fn function(
    name: &str,
    category: &str,
    summary: &str,
    example: &str,
    returns: &str,
    variadic: bool,
    params: Vec<FunctionParam>,
) -> BuiltinFunction {
    BuiltinFunction {
        name: name.into(),
        category: category.into(),
        summary: summary.into(),
        example: Some(example.into()),
        signatures: vec![FunctionSignature {
            params,
            returns: returns.into(),
            variadic,
        }],
        niladic: false,
    }
}

/// Functions only a Fabric warehouse, its endpoint and its snapshots have.
pub fn fabric_functions() -> &'static [BuiltinFunction] {
    static FUNCTIONS: OnceLock<Vec<BuiltinFunction>> = OnceLock::new();
    FUNCTIONS.get_or_init(|| {
        const AI: &str = "AI";
        const AGGREGATE: &str = "Aggregate";
        let text = || param("text", "string", "The text to send to the model.");
        let number = || param("numeric_expression", "number", "The values to aggregate.");
        let quantile = || param("quantile", "float", "A literal from 0.0 to 1.0.");
        vec![
            function(
                "AI_ANALYZE_SENTIMENT",
                AI,
                "Returns the sentiment of a text. Sends the text to an external model. NULL when the model fails, unless ERROR ON ERROR is given.",
                "AI_ANALYZE_SENTIMENT(review_text)",
                "varchar",
                false,
                vec![text()],
            ),
            function(
                "AI_CLASSIFY",
                AI,
                "Returns the label that fits a text best. Sends the text to an external model.",
                "AI_CLASSIFY(ticket_text, 'billing', 'bug', 'question')",
                "varchar",
                true,
                vec![
                    text(),
                    param("class1", "string", "A candidate label."),
                    param("class2", "string", "Another candidate label."),
                ],
            ),
            function(
                "AI_EXTRACT",
                AI,
                "Returns the named properties found in a text as JSON. Sends the text to an external model.",
                "AI_EXTRACT(email_body, 'name', 'order number')",
                "varchar",
                true,
                vec![
                    text(),
                    param("class1", "string", "A property to extract."),
                    param("class2", "string", "Another property to extract."),
                ],
            ),
            function(
                "AI_FIX_GRAMMAR",
                AI,
                "Returns the text with grammar and spelling corrected. Sends the text to an external model.",
                "AI_FIX_GRAMMAR(comment_text)",
                "varchar",
                false,
                vec![text()],
            ),
            function(
                "AI_GENERATE_RESPONSE",
                AI,
                "Returns a model's answer to a prompt. Sends the prompt and data to an external model.",
                "AI_GENERATE_RESPONSE('Write a short reply to this review:', review_text)",
                "varchar",
                false,
                vec![
                    param("prompt", "string", "The instruction for the model."),
                    FunctionParam {
                        optional: true,
                        ..param("data", "string", "Text the prompt works on.")
                    },
                ],
            ),
            function(
                "AI_SUMMARIZE",
                AI,
                "Returns a summary of a text. Sends the text to an external model.",
                "AI_SUMMARIZE(article_body)",
                "varchar",
                false,
                vec![text()],
            ),
            function(
                "AI_TRANSLATE",
                AI,
                "Returns the text in another language. Sends the text to an external model.",
                "AI_TRANSLATE(review_text, 'en')",
                "varchar",
                false,
                vec![
                    text(),
                    param(
                        "lang_code",
                        "string",
                        "'de', 'en', 'fr', 'it', 'es', 'el', 'pl', 'sv', 'fi' or 'cs'.",
                    ),
                ],
            ),
            function(
                "MEDIAN",
                AGGREGATE,
                "Returns the median. Also works as a window function with OVER (PARTITION BY ...).",
                "MEDIAN(unit_price)",
                "float",
                false,
                vec![number()],
            ),
            function(
                "APPROX_MEDIAN",
                AGGREGATE,
                "Returns an approximate median, faster than MEDIAN on large tables.",
                "APPROX_MEDIAN(unit_price)",
                "float",
                false,
                vec![number()],
            ),
            function(
                "QUANTILE",
                AGGREGATE,
                "Returns the given quantile of the values.",
                "QUANTILE(0.95, duration_ms)",
                "float",
                false,
                vec![quantile(), number()],
            ),
            function(
                "APPROX_QUANTILE",
                AGGREGATE,
                "Returns an approximate quantile, faster than QUANTILE on large tables.",
                "APPROX_QUANTILE(0.95, duration_ms)",
                "float",
                false,
                vec![quantile(), number()],
            ),
        ]
    })
}

/// The function named `name` that only `surface` has.
pub fn fabric_function(surface: FabricSurface, name: &str) -> Option<&'static BuiltinFunction> {
    if !surface.has_warehouse_limits() {
        return None;
    }
    fabric_functions()
        .iter()
        .find(|f| f.name.eq_ignore_ascii_case(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_external_calls_outside_comments_strings_and_user_functions() {
        let sql = "-- AI_SUMMARIZE(x)\nSELECT 'AI_CLASSIFY(a)', dbo.AI_SUMMARIZE(b), ai_translate(c, 'en') FROM t";
        let calls = external_ai_calls(sql);
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0].function, "AI_TRANSLATE");
        assert_eq!(&sql[calls[0].start..calls[0].end], "ai_translate");
    }

    #[test]
    fn chunking_and_columns_are_not_external_calls() {
        for sql in [
            "SELECT * FROM AI_GENERATE_CHUNKS(source = body, chunk_type = FIXED)",
            "SELECT AI_SUMMARIZE FROM t",
            "SELECT email FROM t",
        ] {
            assert!(external_ai_calls(sql).is_empty(), "{sql}");
        }
        assert_eq!(
            external_ai_calls("SELECT AI_GENERATE_EMBEDDINGS(body USE MODEL m) FROM t").len(),
            1
        );
    }

    #[test]
    fn every_external_fabric_function_is_documented() {
        for name in EXTERNAL_AI_FUNCTIONS {
            // Embeddings belong to SQL Server 2025 and SQL databases.
            let fabric = fabric_function(FabricSurface::Warehouse, name).is_some();
            assert_eq!(fabric, name != "AI_GENERATE_EMBEDDINGS", "{name}");
        }
        assert!(fabric_function(FabricSurface::SqlDatabase, "MEDIAN").is_none());
    }
}
