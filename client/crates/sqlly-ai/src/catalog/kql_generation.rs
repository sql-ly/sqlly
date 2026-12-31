//! Catalog-grounded KQL generation: the loop of [`super::sql_generation`] with
//! KQL rules in the prompt and a checker the caller supplies, because KQL
//! analysis lives above this crate.

use super::llm::{DynLlmProvider, LlmError};
use super::sql_generation::{
    GenerationTarget, SqlGenerationOptions, SqlGenerationResult, fenced_block, generate_for,
    render_validation_feedback,
};
use super::store::CatalogStore;
use super::validation::SqlValidationResult;

/// How to write KQL, for any prompt that asks a model for it. Later rules
/// overrule the SQL wording of the shared system prompt.
pub const KQL_RULES: &str = "\
The database is Kusto (Azure Data Explorer, Microsoft Fabric Eventhouse or Azure Monitor). Write KQL, never SQL. Rules about SQL above do not apply.
Start from a table and pipe it through operators, one per line: Table | where ... | summarize ... by ... | top ...
Names and string comparisons are case-sensitive. Write names exactly as the schema lists them, without a database or schema prefix, and quote a name with spaces or punctuation as ['my column'].
Filter on the table's datetime column first, for example where Timestamp > ago(1d). If the request names no period, choose a recent one.
Prefer has over contains for whole words, and =~ only when case must be ignored.
Always give join a kind, for example join kind=inner, and put the smaller input on the left.
Use count(), dcount(), avg(), percentile() and arg_max() inside summarize only. Group time with bin(Timestamp, 1h).
Read a dynamic column with a path and convert it: tostring(Properties.user).
End with take, top or summarize so the result stays small.
Do not write management commands (text that starts with a dot), and do not use externaldata, external_table, cluster(), database() or a plugin that calls another service.
End each let statement with a semicolon.";

/// Worked examples with made-up names, which the model must not reuse.
pub const KQL_EXAMPLES: &str = "\
Examples of style only; their names are not in this database:
Errors per hour over the last day:
Requests
| where StartTime > ago(1d)
| where Success == false
| summarize Errors = count() by bin(StartTime, 1h)
| order by StartTime asc
The latest row for each device:
Telemetry
| where EnqueuedAt > ago(7d)
| summarize arg_max(EnqueuedAt, *) by DeviceId
Share of requests that failed, by region:
Requests
| where StartTime > ago(1d)
| summarize Total = count(), Failed = countif(Success == false) by Region
| extend FailedPercent = round(100.0 * Failed / Total, 2)
| top 20 by FailedPercent desc";

const KQL_OUTPUT_INSTRUCTION: &str = "\
Return exactly one KQL query that answers the request, with any let statements it needs.
Output it inside a single ```kql fenced code block and nothing else.
Do not include explanations or a second query.";

/// Generate a checked KQL query for a natural-language `question`. `check`
/// judges every attempt; `options.dialect` and the tenant fields are unused.
pub async fn generate_kql(
    store: &CatalogStore,
    provider: &DynLlmProvider,
    question: &str,
    options: &SqlGenerationOptions,
    check: &(dyn Fn(&str) -> SqlValidationResult + Send + Sync),
) -> Result<SqlGenerationResult, LlmError> {
    let instruction = format!("{KQL_RULES}\n\n{KQL_EXAMPLES}\n\n{KQL_OUTPUT_INSTRUCTION}");
    let check = |kql: &str| Ok::<_, LlmError>(check(kql));
    let target = GenerationTarget {
        instruction: &instruction,
        extract: extract_kql,
        correct: compose_correction,
        check: &check,
    };
    generate_for(store, provider, question, options, &target).await
}

/// The query in a model's answer: a block tagged as KQL, then any block, then
/// the whole answer.
pub fn extract_kql(text: &str) -> String {
    ["kql", "kusto", "csl"]
        .into_iter()
        .find_map(|tag| fenced_block(text, Some(tag)))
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
Previous KQL attempt {attempt} failed SQLLY's checks:\n\
```kql\n{prior}\n```\n\n\
Findings to fix:\n{feedback}\n\n\
Return one corrected KQL query that resolves these findings while preserving the original \
request's intent. Do not introduce unrelated changes."
    )
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::catalog::intent::SqlIntent;
    use crate::catalog::llm::{
        CompletionRequest, CompletionResponse, LlmPrompt, LlmProvider, LlmResponse,
    };
    use crate::catalog::validation::{SqlIssueCode, SqlIssueSeverity, SqlValidationIssue};

    /// Answers in order and records every prompt.
    struct Scripted {
        answers: Mutex<Vec<&'static str>>,
        prompts: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl LlmProvider for Scripted {
        async fn complete(
            &self,
            request: CompletionRequest,
        ) -> Result<CompletionResponse, LlmError> {
            self.prompts.lock().unwrap().push(format!("{request:?}"));
            Ok(CompletionResponse::new(
                self.answers.lock().unwrap().remove(0),
            ))
        }

        async fn ask(&self, prompt: LlmPrompt) -> Result<LlmResponse, LlmError> {
            self.prompts.lock().unwrap().push(format!("{prompt:?}"));
            Ok(LlmResponse::new(self.answers.lock().unwrap().remove(0)))
        }

        fn provider_id(&self) -> &str {
            "scripted"
        }
    }

    fn scripted(answers: &[&'static str]) -> Arc<Scripted> {
        Arc::new(Scripted {
            answers: Mutex::new(answers.to_vec()),
            prompts: Mutex::new(Vec::new()),
        })
    }

    /// Accepts anything that mentions `Orders`.
    fn knows_orders(kql: &str) -> SqlValidationResult {
        let known = kql.contains("Orders");
        SqlValidationResult {
            is_valid: known,
            requires_confirmation: false,
            detected_intent: SqlIntent::Select,
            issues: if known {
                vec![]
            } else {
                vec![SqlValidationIssue {
                    code: SqlIssueCode::UnresolvedTable,
                    severity: SqlIssueSeverity::Error,
                    message: "Unknown table".into(),
                    identifier: None,
                    object_keys: vec![],
                    span: None,
                }]
            },
            referenced_objects: vec![],
            referenced_columns: vec![],
        }
    }

    #[tokio::test]
    async fn a_query_that_fails_the_check_is_corrected_once() {
        let store = CatalogStore::open_in_memory().unwrap();
        let model = scripted(&[
            "```kql\nGhosts | take 1\n```",
            "```kusto\nOrders | take 1\n```",
        ]);
        let provider: DynLlmProvider = model.clone();
        let result = generate_kql(
            &store,
            &provider,
            "show one order",
            &SqlGenerationOptions::default(),
            &knows_orders,
        )
        .await
        .unwrap();
        assert_eq!(result.sql, "Orders | take 1");
        assert!(result.validation.is_valid);
        assert_eq!(result.attempts.len(), 2);
        let prompts = model.prompts.lock().unwrap();
        assert!(prompts[0].contains("never SQL"));
        assert!(prompts[1].contains("Unknown table"));
        assert!(prompts[1].contains("Ghosts | take 1"));
    }

    #[test]
    fn the_query_is_found_however_the_block_is_tagged() {
        for answer in [
            "Here:\n```kql\nT | take 1\n```\nDone",
            "```kusto\nT | take 1\n```",
            "```\nT | take 1\n```",
            "  T | take 1\n",
        ] {
            assert_eq!(extract_kql(answer), "T | take 1", "{answer}");
        }
        assert_eq!(extract_kql(""), "");
    }
}
