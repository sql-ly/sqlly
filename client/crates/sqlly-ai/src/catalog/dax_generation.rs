//! Catalog-grounded DAX generation: the loop of [`super::sql_generation`] with
//! DAX rules in the prompt and a checker the caller supplies, because DAX
//! analysis lives above this crate.

use super::llm::{DynLlmProvider, LlmError};
use super::sql_generation::{
    GenerationTarget, SqlGenerationOptions, SqlGenerationResult, fenced_block, generate_for,
    render_validation_feedback,
};
use super::store::CatalogStore;
use super::validation::SqlValidationResult;

/// How to write DAX, for any prompt that asks a model for it. Later rules
/// overrule the SQL wording of the shared system prompt.
pub const DAX_RULES: &str = "\
The connection is a semantic model (Power BI, Microsoft Fabric or Analysis Services). Write DAX, never SQL. Rules about SQL above do not apply.
A query starts with EVALUATE and returns a table. Put DEFINE with its MEASURE or VAR lines before EVALUATE if it needs them.
Write a column as 'Table'[Column] with the names exactly as the schema lists them, without a database or schema prefix. Write a measure as [Measure], without its table.
Columns of type measure are the model's own measures. Use one that fits instead of writing the calculation again.
Group with SUMMARIZECOLUMNS('Table'[Column], \"Name\", [Measure]). Return a single value with ROW(\"Name\", expression).
Filter with CALCULATETABLE, FILTER or TREATAS. The model's relationships join its tables, so do not write joins.
Text is in double quotes. Write a date as DATE(2024, 1, 31).
Limit the rows with TOPN and sort with ORDER BY after the table expression.
A query can only read. Nothing can change the model or its data from here, so do not propose that.
Do not write MDX and do not read $SYSTEM.";

/// Worked examples with made-up names, which the model must not reuse.
pub const DAX_EXAMPLES: &str = "\
Examples of style only; their names are not in this model:
Revenue by year:
EVALUATE
SUMMARIZECOLUMNS('Calendar'[Year], \"Revenue\", [Total Revenue])
ORDER BY 'Calendar'[Year]
The ten products with the most units sold in 2024:
EVALUATE
TOPN(
    10,
    SUMMARIZECOLUMNS(
        'Product'[Name],
        TREATAS({2024}, 'Calendar'[Year]),
        \"Units\", SUM('Orders'[Quantity])
    ),
    [Units], DESC
)
ORDER BY [Units] DESC
How many customers there are:
EVALUATE
ROW(\"Customers\", COUNTROWS('Customer'))";

const DAX_OUTPUT_INSTRUCTION: &str = "\
Return exactly one DAX query that answers the request, with DEFINE before it if it needs that.
Output it inside a single ```dax fenced code block and nothing else.
Do not include explanations or a second query.";

/// Generate a checked DAX query for a natural-language `question`. `check`
/// judges every attempt; `options.dialect` and the tenant fields are unused.
pub async fn generate_dax(
    store: &CatalogStore,
    provider: &DynLlmProvider,
    question: &str,
    options: &SqlGenerationOptions,
    check: &(dyn Fn(&str) -> SqlValidationResult + Send + Sync),
) -> Result<SqlGenerationResult, LlmError> {
    let instruction = format!("{DAX_RULES}\n\n{DAX_EXAMPLES}\n\n{DAX_OUTPUT_INSTRUCTION}");
    let check = |dax: &str| Ok::<_, LlmError>(check(dax));
    let target = GenerationTarget {
        instruction: &instruction,
        extract: extract_dax,
        correct: compose_correction,
        check: &check,
    };
    generate_for(store, provider, question, options, &target).await
}

/// The query in a model's answer: a block tagged as DAX, then any block, then
/// the whole answer.
pub fn extract_dax(text: &str) -> String {
    fenced_block(text, Some("dax"))
        .or_else(|| fenced_block(text, None))
        .unwrap_or_else(|| text.trim().to_string())
}

fn compose_correction(
    question: &str,
    prior: &str,
    validation: &SqlValidationResult,
    attempt: usize,
) -> String {
    let feedback = render_validation_feedback(validation);
    format!(
        "Original request:\n{question}\n\n\
Previous DAX attempt {attempt} failed SQLLY's checks:\n\
```dax\n{prior}\n```\n\n\
Findings to fix:\n{feedback}\n\n\
Return one corrected DAX query that resolves these findings while preserving the original \
request's intent. Do not introduce unrelated changes."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_query_is_found_however_the_block_is_tagged() {
        for answer in [
            "Here:\n```dax\nEVALUATE T\n```\nDone",
            "```DAX\nEVALUATE T\n```",
            "```\nEVALUATE T\n```",
            "```sql\nSELECT 1\n```\n```dax\nEVALUATE T\n```",
            "  EVALUATE T\n",
        ] {
            assert_eq!(extract_dax(answer), "EVALUATE T", "{answer}");
        }
        assert_eq!(extract_dax(""), "");
    }
}
