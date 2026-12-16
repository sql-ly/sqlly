use std::fmt::Write as _;

use serde::Serialize;

use crate::distance::VectorMetric;
use crate::error::{Result, RetrievalError};
use crate::evidence::ExecutionMode;
use crate::model::{
    FilterSpec, FilterStage, FusionConfig, ResolvedDataset, SearchConfig, SearchInput, SearchMode,
};
#[path = "codegen_typescript.rs"]
mod typescript;
use typescript::*;

pub const LANCEDB_EXPORT_VERSION: &str = "0.42.1";
pub const PYTHON_DEPENDENCY_GUIDANCE: &str = "python -m pip install \"lancedb==0.42.1\"";
pub const RUST_DEPENDENCY_GUIDANCE: &str = "lancedb = \"=0.42.1\"\ntokio = { version = \"=1.54.1\", features = [\"macros\", \"rt-multi-thread\"] }\nfutures-util = \"=0.3.34\"";
pub const TYPESCRIPT_DEPENDENCY_GUIDANCE: &str = "npm install --save-exact @lancedb/lancedb@0.42.1";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RetrievalCodeLanguage {
    Python,
    Rust,
    TypeScript,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GeneratedCode {
    pub language: RetrievalCodeLanguage,
    pub code: String,
    pub dependency_guidance: &'static str,
    pub resolved_dataset_version: u64,
    pub execution: ExecutionMode,
    pub filter: Option<FilterSpec>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UnsupportedCode {
    pub language: RetrievalCodeLanguage,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "status", content = "export", rename_all = "snake_case")]
pub enum CodegenOutcome {
    Generated(GeneratedCode),
    Unsupported(UnsupportedCode),
}

pub fn generate_retrieval_code(
    language: RetrievalCodeLanguage,
    config: &SearchConfig,
    resolved_dataset: &ResolvedDataset,
) -> Result<CodegenOutcome> {
    config.validate_resolved(resolved_dataset)?;
    if matches!(
        config.fusion,
        Some(FusionConfig::ReciprocalRankFusion { rank_constant: 0 })
    ) {
        return Err(RetrievalError::InvalidDomain(
            "RRF rank constant must be greater than zero".into(),
        ));
    }
    if let Some(reason) = unsupported_reason(language, config) {
        return Ok(unsupported(language, reason));
    }
    let vector = match &config.input {
        SearchInput::Vector(vector) => Some(vector.as_slice()),
        SearchInput::Hybrid {
            vector: Some(vector),
            ..
        } => Some(vector.as_slice()),
        _ => None,
    };
    if let Some(index) = vector
        .into_iter()
        .flatten()
        .position(|value| !(*value as f32).is_finite())
    {
        return Err(RetrievalError::InvalidDomain(format!(
            "query vector value at index {index} is outside the finite float32 range used by LanceDB"
        )));
    }
    const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
    if language == RetrievalCodeLanguage::TypeScript
        && (resolved_dataset.version > MAX_SAFE_INTEGER || config.top_k as u64 > MAX_SAFE_INTEGER)
    {
        return Ok(unsupported(
            language,
            "the resolved version or top K exceeds TypeScript's safe integer range",
        ));
    }

    let filter = config.filters.first().cloned();
    let code = match language {
        RetrievalCodeLanguage::Python => python_code(config, resolved_dataset, vector)?,
        RetrievalCodeLanguage::Rust => rust_code(config, resolved_dataset, vector)?,
        RetrievalCodeLanguage::TypeScript => typescript_code(config, resolved_dataset, vector)?,
    };
    Ok(CodegenOutcome::Generated(GeneratedCode {
        language,
        code,
        dependency_guidance: match language {
            RetrievalCodeLanguage::Python => PYTHON_DEPENDENCY_GUIDANCE,
            RetrievalCodeLanguage::Rust => RUST_DEPENDENCY_GUIDANCE,
            RetrievalCodeLanguage::TypeScript => TYPESCRIPT_DEPENDENCY_GUIDANCE,
        },
        resolved_dataset_version: resolved_dataset.version,
        execution: config.execution,
        filter,
    }))
}

fn unsupported_reason(language: RetrievalCodeLanguage, config: &SearchConfig) -> Option<String> {
    if config.reranker.is_some() {
        return Some("reranker execution is not exported".into());
    }
    match config.mode {
        SearchMode::RawVector => {
            if !config.fts_fields.is_empty() || config.fusion.is_some() {
                return Some(
                    "FTS fields and hybrid fusion require full-text or hybrid mode".into(),
                );
            }
        }
        SearchMode::TextToVector => {
            return Some("model inference is not exported; provide a raw query vector".into());
        }
        SearchMode::SimilarToRow => {
            return Some(
                "row-to-vector inference is not exported; provide a raw query vector".into(),
            );
        }
        SearchMode::FullText => {
            if config.fts_fields.len() != 1 {
                return Some("full-text export requires exactly one explicit FTS field".into());
            }
            if config.fusion.is_some() {
                return Some("hybrid fusion requires hybrid mode".into());
            }
        }
        SearchMode::Hybrid => {
            if config.fts_fields.len() != 1 {
                return Some("hybrid export requires exactly one explicit FTS field".into());
            }
            if matches!(config.input, SearchInput::Hybrid { vector: None, .. }) {
                return Some(
                    "model inference is not exported; hybrid search requires a raw query vector"
                        .into(),
                );
            }
        }
    }
    if language == RetrievalCodeLanguage::TypeScript
        && matches!(config.mode, SearchMode::FullText | SearchMode::Hybrid)
        && config
            .filters
            .first()
            .is_some_and(|filter| filter.stage == FilterStage::PostFilter)
    {
        return Some(
            "TypeScript LanceDB 0.42.1 does not expose post-filtering for full-text queries; use pre_filter"
                .into(),
        );
    }
    if !config.index_params.is_empty() {
        return Some(
            "arbitrary index parameters are not exported; only exact or approximate mode is supported"
                .into(),
        );
    }
    if config.filters.len() > 1 {
        return Some("only one filter with explicit pre/post semantics is exported".into());
    }
    if config.dataset.namespace.is_some() {
        return Some("dataset namespace mapping is not exported".into());
    }
    None
}

fn unsupported(language: RetrievalCodeLanguage, reason: impl Into<String>) -> CodegenOutcome {
    CodegenOutcome::Unsupported(UnsupportedCode {
        language,
        reason: reason.into(),
    })
}

fn python_code(
    config: &SearchConfig,
    resolved_dataset: &ResolvedDataset,
    vector: Option<&[f64]>,
) -> Result<String> {
    match config.mode {
        SearchMode::RawVector => python_vector_code(
            config,
            resolved_dataset,
            vector.expect("validated raw query vector"),
        ),
        SearchMode::FullText => python_full_text_code(config, resolved_dataset),
        SearchMode::Hybrid => python_hybrid_code(
            config,
            resolved_dataset,
            vector.expect("validated hybrid query vector"),
        ),
        SearchMode::TextToVector | SearchMode::SimilarToRow => {
            unreachable!("unsupported modes return before code generation")
        }
    }
}

fn python_preamble(
    config: &SearchConfig,
    resolved_dataset: &ResolvedDataset,
    search_mode: &str,
    extra_comment: Option<&str>,
) -> Result<String> {
    let table = json_literal(&config.dataset.table)?;
    let mut open_arguments = format!("{table}, version={}", resolved_dataset.version);
    if let Some(branch) = &config.dataset.branch {
        write!(open_arguments, ", branch={}", json_literal(branch)?)
            .expect("writing to a String cannot fail");
    }
    let mut code = format!(
        "# Dependency: {PYTHON_DEPENDENCY_GUIDANCE}\n# Set SQLLY_LANCEDB_URI to a local path or a credential-free URI. Supply credentials through your secret store, never this file.\n# Resolved dataset version: {}\n# Filter semantics: {}\n# Search mode: {search_mode}\n",
        resolved_dataset.version,
        filter_label(config.filters.first()),
    );
    if let Some(comment) = extra_comment {
        writeln!(code, "# {comment}").expect("writing to a String cannot fail");
    }
    writeln!(
        code,
        "# Stable identity: _rowid at the resolved dataset version.\n# Runtime execution was not performed by SQLLY's code generator.\nimport json\nimport os\n\nimport lancedb\n\n\ndef run_search():\n    database_uri = os.environ[\"SQLLY_LANCEDB_URI\"]\n    db = lancedb.connect(database_uri)\n    table = db.open_table({open_arguments})"
    )
    .expect("writing to a String cannot fail");
    Ok(code)
}

fn push_python_filter(
    code: &mut String,
    query_vars: &[&str],
    filter: Option<&FilterSpec>,
) -> Result<()> {
    let Some(filter) = filter else {
        return Ok(());
    };
    let expression = json_literal(&filter.expression)?;
    let prefilter = match filter.stage {
        FilterStage::PreFilter => "True",
        FilterStage::PostFilter => "False",
    };
    for var in query_vars {
        writeln!(
            code,
            "    {var} = {var}.where({expression}, prefilter={prefilter})"
        )
        .expect("writing to a String cannot fail");
    }
    Ok(())
}

fn python_vector_code(
    config: &SearchConfig,
    resolved_dataset: &ResolvedDataset,
    vector: &[f64],
) -> Result<String> {
    let vector_field = json_literal(config.vector_field.as_deref().expect("validated field"))?;
    let metric = python_string(metric_name(config))?;
    let vector = number_list(vector, ", ");
    let mut code = python_preamble(config, resolved_dataset, "raw_vector", None)?;
    writeln!(
        code,
        "    query = (\n        table.search([{vector}], vector_column_name={vector_field})\n        .distance_type({metric})\n        .limit({})\n        .with_row_id(True)\n    )",
        config.top_k,
    )
    .expect("writing to a String cannot fail");
    if config.execution == ExecutionMode::Exact {
        code.push_str("    query = query.bypass_vector_index()\n");
    } else {
        code.push_str("    # Approximate search is requested; LanceDB uses a flat search when no index exists.\n");
    }
    push_python_filter(&mut code, &["query"], config.filters.first())?;
    code.push_str("    return query.to_list()\n\n\ndef stable_projection(rows):\n    return [\n        {\"rank\": rank, \"_rowid\": row[\"_rowid\"]}\n        for rank, row in enumerate(rows, start=1)\n    ]\n\n\nif __name__ == \"__main__\":\n    print(json.dumps(stable_projection(run_search()), allow_nan=False))\n");
    Ok(code)
}

fn python_full_text_code(
    config: &SearchConfig,
    resolved_dataset: &ResolvedDataset,
) -> Result<String> {
    let SearchInput::Text(text) = &config.input else {
        unreachable!("validated full-text input")
    };
    let text = json_literal(text)?;
    let field = json_literal(&config.fts_fields[0])?;
    let mut code = python_preamble(config, resolved_dataset, "full_text", None)?;
    writeln!(
        code,
        "    query = (\n        table.search({text}, query_type=\"fts\", fts_columns={field})\n        .limit({})\n        .with_row_id(True)\n    )",
        config.top_k,
    )
    .expect("writing to a String cannot fail");
    push_python_filter(&mut code, &["query"], config.filters.first())?;
    code.push_str("    return query.to_list()\n\n\ndef stable_projection(rows):\n    return [\n        {\"rank\": rank, \"_rowid\": row[\"_rowid\"], \"_score\": row[\"_score\"]}\n        for rank, row in enumerate(rows, start=1)\n    ]\n\n\nif __name__ == \"__main__\":\n    print(json.dumps(stable_projection(run_search()), allow_nan=False))\n");
    Ok(code)
}

fn python_hybrid_code(
    config: &SearchConfig,
    resolved_dataset: &ResolvedDataset,
    vector: &[f64],
) -> Result<String> {
    let SearchInput::Hybrid { text, .. } = &config.input else {
        unreachable!("validated hybrid input")
    };
    let text = json_literal(text)?;
    let field = json_literal(&config.fts_fields[0])?;
    let vector_field = json_literal(config.vector_field.as_deref().expect("validated field"))?;
    let metric = python_string(metric_name(config))?;
    let vector = number_list(vector, ", ");
    let FusionConfig::ReciprocalRankFusion { rank_constant } =
        config.fusion.expect("validated fusion");
    let mut code = python_preamble(
        config,
        resolved_dataset,
        "hybrid_rrf_independently_measured",
        Some(
            "RRF: one-based ranks from independent top-K components; score ties use ascending _rowid.",
        ),
    )?;
    writeln!(
        code,
        "    top_k = {}\n    rrf_rank_constant = {rank_constant}",
        config.top_k,
    )
    .expect("writing to a String cannot fail");
    writeln!(
        code,
        "    vector_query = (\n        table.search([{vector}], vector_column_name={vector_field})\n        .distance_type({metric})\n        .limit(top_k)\n        .with_row_id(True)\n    )"
    )
    .expect("writing to a String cannot fail");
    if config.execution == ExecutionMode::Exact {
        code.push_str("    vector_query = vector_query.bypass_vector_index()\n");
    } else {
        code.push_str("    # Approximate vector search is requested; LanceDB uses a flat search when no index exists.\n");
    }
    writeln!(
        code,
        "    fts_query = (\n        table.search({text}, query_type=\"fts\", fts_columns={field})\n        .limit(top_k)\n        .with_row_id(True)\n    )"
    )
    .expect("writing to a String cannot fail");
    push_python_filter(
        &mut code,
        &["vector_query", "fts_query"],
        config.filters.first(),
    )?;
    code.push_str(
        r#"    vector_results = vector_query.to_list()
    fts_results = fts_query.to_list()
    fused = {}

    for rank, row in enumerate(vector_results, start=1):
        row_id = row["_rowid"]
        evidence = fused.setdefault(
            row_id,
            {
                "_relevance_score": 0.0,
                "_vector_rank": None,
                "_fts_rank": None,
                "_vector_score": None,
                "_fts_score": None,
            },
        )
        evidence["_relevance_score"] += 1.0 / (rrf_rank_constant + rank)
        evidence["_vector_rank"] = rank
        evidence["_vector_score"] = row["_distance"]

    for rank, row in enumerate(fts_results, start=1):
        row_id = row["_rowid"]
        evidence = fused.setdefault(
            row_id,
            {
                "_relevance_score": 0.0,
                "_vector_rank": None,
                "_fts_rank": None,
                "_vector_score": None,
                "_fts_score": None,
            },
        )
        evidence["_relevance_score"] += 1.0 / (rrf_rank_constant + rank)
        evidence["_fts_rank"] = rank
        evidence["_fts_score"] = row["_score"]

    ordered = sorted(
        fused.items(), key=lambda item: (-item[1]["_relevance_score"], item[0])
    )
    return [
        {"rank": rank, "_rowid": row_id, **evidence}
        for rank, (row_id, evidence) in enumerate(ordered[:top_k], start=1)
    ]

if __name__ == "__main__":
    print(json.dumps(run_search(), allow_nan=False))
"#,
    );
    Ok(code)
}

fn rust_code(
    config: &SearchConfig,
    resolved_dataset: &ResolvedDataset,
    vector: Option<&[f64]>,
) -> Result<String> {
    match config.mode {
        SearchMode::RawVector => rust_vector_code(
            config,
            resolved_dataset,
            vector.expect("validated raw query vector"),
        ),
        SearchMode::FullText => rust_full_text_code(config, resolved_dataset),
        SearchMode::Hybrid => rust_hybrid_code(
            config,
            resolved_dataset,
            vector.expect("validated hybrid query vector"),
        ),
        SearchMode::TextToVector | SearchMode::SimilarToRow => {
            unreachable!("unsupported modes return before code generation")
        }
    }
}

fn rust_header(
    config: &SearchConfig,
    resolved_dataset: &ResolvedDataset,
    search_mode: &str,
    extra_comment: Option<&str>,
) -> String {
    let mut code = String::from("// Cargo.toml [dependencies]:\n");
    for line in RUST_DEPENDENCY_GUIDANCE.lines() {
        writeln!(code, "// {line}").expect("writing to a String cannot fail");
    }
    writeln!(
        code,
        "// Set SQLLY_LANCEDB_URI to a local path or a credential-free URI. Supply credentials through your secret store, never this file.\n// Resolved dataset version: {}\n// Filter semantics: {}\n// Search mode: {search_mode}",
        resolved_dataset.version,
        filter_label(config.filters.first()),
    )
    .expect("writing to a String cannot fail");
    if let Some(comment) = extra_comment {
        writeln!(code, "// {comment}").expect("writing to a String cannot fail");
    }
    code.push_str("// Stable identity: _rowid at the resolved dataset version.\n// Runtime execution was not performed by SQLLY's code generator.\n");
    code
}

fn push_rust_open_table(
    code: &mut String,
    config: &SearchConfig,
    resolved_dataset: &ResolvedDataset,
) {
    let table = rust_string_literal(&config.dataset.table);
    writeln!(
        code,
        "    let database_uri = env::var(\"SQLLY_LANCEDB_URI\").expect(\"set SQLLY_LANCEDB_URI\");\n    let connection = lancedb::connect(&database_uri).execute().await?;\n    let table = connection\n        .open_table({table})"
    )
    .expect("writing to a String cannot fail");
    if let Some(branch) = &config.dataset.branch {
        writeln!(code, "        .branch({})", rust_string_literal(branch))
            .expect("writing to a String cannot fail");
    }
    writeln!(
        code,
        "        .version({})\n        .execute()\n        .await?;",
        resolved_dataset.version
    )
    .expect("writing to a String cannot fail");
}

fn push_rust_filter(code: &mut String, query_vars: &[&str], filter: Option<&FilterSpec>) {
    let Some(filter) = filter else {
        return;
    };
    let expression = rust_string_literal(&filter.expression);
    for var in query_vars {
        writeln!(code, "    {var} = {var}.only_if({expression});")
            .expect("writing to a String cannot fail");
    }
    if filter.stage == FilterStage::PostFilter {
        for var in query_vars {
            writeln!(code, "    {var} = {var}.postfilter();")
                .expect("writing to a String cannot fail");
        }
    }
}

fn rust_vector_code(
    config: &SearchConfig,
    resolved_dataset: &ResolvedDataset,
    vector: &[f64],
) -> Result<String> {
    let vector_field =
        rust_string_literal(config.vector_field.as_deref().expect("validated field"));
    let metric = rust_metric(config);
    let vector = rust_number_list(vector);
    let mut code = rust_header(config, resolved_dataset, "raw_vector", None);
    code.push_str(
        "use std::env;\n\nuse futures_util::TryStreamExt;\nuse lancedb::arrow::arrow_array::{Array, UInt64Array};\nuse lancedb::query::{ExecutableQuery, QueryBase};\nuse lancedb::{DistanceType, Result};\n\n#[tokio::main]\nasync fn main() -> Result<()> {\n",
    );
    push_rust_open_table(&mut code, config, resolved_dataset);
    writeln!(
        code,
        "    let query_vector: Vec<f32> = vec![{vector}];\n    let mut query = table\n        .query()\n        .nearest_to(query_vector)?\n        .column({vector_field})\n        .distance_type({metric})\n        .limit({})\n        .with_row_id();",
        config.top_k
    )
    .expect("writing to a String cannot fail");
    if config.execution == ExecutionMode::Exact {
        code.push_str("    query = query.bypass_vector_index();\n");
    } else {
        code.push_str("    // Approximate search is requested; LanceDB uses a flat search when no index exists.\n");
    }
    push_rust_filter(&mut code, &["query"], config.filters.first());
    code.push_str("    let mut results = query.execute().await?;\n    let mut rank = 0_usize;\n    while let Some(batch) = results.try_next().await? {\n        let row_ids = batch\n            .column_by_name(\"_rowid\")\n            .expect(\"LanceDB vector results include _rowid\")\n            .as_any()\n            .downcast_ref::<UInt64Array>()\n            .expect(\"LanceDB _rowid is UInt64\");\n        for row in 0..batch.num_rows() {\n            assert!(!row_ids.is_null(row), \"LanceDB returned a null _rowid\");\n            rank += 1;\n            println!(\"{{\\\"rank\\\":{rank},\\\"_rowid\\\":{}}}\", row_ids.value(row));\n        }\n    }\n    Ok(())\n}\n");
    Ok(code)
}

fn rust_full_text_code(
    config: &SearchConfig,
    resolved_dataset: &ResolvedDataset,
) -> Result<String> {
    let SearchInput::Text(text) = &config.input else {
        unreachable!("validated full-text input")
    };
    let text = rust_string_literal(text);
    let field = rust_string_literal(&config.fts_fields[0]);
    let mut code = rust_header(config, resolved_dataset, "full_text", None);
    code.push_str(
        "use std::env;\n\nuse futures_util::TryStreamExt;\nuse lancedb::arrow::arrow_array::{Array, Float32Array, UInt64Array};\nuse lancedb::index::scalar::FullTextSearchQuery;\nuse lancedb::query::{ExecutableQuery, QueryBase};\n\n#[tokio::main]\nasync fn main() -> Result<(), Box<dyn std::error::Error>> {\n",
    );
    push_rust_open_table(&mut code, config, resolved_dataset);
    writeln!(
        code,
        "    let mut query = table\n        .query()\n        .full_text_search(FullTextSearchQuery::new({text}.into()).with_column({field}.into())?)\n        .limit({})\n        .with_row_id();",
        config.top_k
    )
    .expect("writing to a String cannot fail");
    push_rust_filter(&mut code, &["query"], config.filters.first());
    code.push_str("    let mut results = query.execute().await?;\n    let mut rank = 0_usize;\n    while let Some(batch) = results.try_next().await? {\n        let row_ids = batch\n            .column_by_name(\"_rowid\")\n            .expect(\"LanceDB full-text results include _rowid\")\n            .as_any()\n            .downcast_ref::<UInt64Array>()\n            .expect(\"LanceDB _rowid is UInt64\");\n        let scores = batch\n            .column_by_name(\"_score\")\n            .expect(\"LanceDB full-text results include _score\")\n            .as_any()\n            .downcast_ref::<Float32Array>()\n            .expect(\"LanceDB _score is Float32\");\n        for row in 0..batch.num_rows() {\n            assert!(!row_ids.is_null(row), \"LanceDB returned a null _rowid\");\n            assert!(!scores.is_null(row), \"LanceDB returned a null _score\");\n            let score = scores.value(row);\n            assert!(score.is_finite(), \"LanceDB returned a non-finite _score\");\n            rank += 1;\n            println!(\"{{\\\"rank\\\":{rank},\\\"_rowid\\\":{},\\\"_score\\\":{score}}}\", row_ids.value(row));\n        }\n    }\n    Ok(())\n}\n");
    Ok(code)
}

fn rust_hybrid_code(
    config: &SearchConfig,
    resolved_dataset: &ResolvedDataset,
    vector: &[f64],
) -> Result<String> {
    let SearchInput::Hybrid { text, .. } = &config.input else {
        unreachable!("validated hybrid input")
    };
    let text = rust_string_literal(text);
    let field = rust_string_literal(&config.fts_fields[0]);
    let vector_field =
        rust_string_literal(config.vector_field.as_deref().expect("validated field"));
    let metric = rust_metric(config);
    let vector = rust_number_list(vector);
    let FusionConfig::ReciprocalRankFusion { rank_constant } =
        config.fusion.expect("validated fusion");
    let mut code = rust_header(
        config,
        resolved_dataset,
        "hybrid_rrf_independently_measured",
        Some(
            "RRF: one-based ranks from independent top-K components; score ties use ascending _rowid.",
        ),
    );
    code.push_str(
        "use std::collections::BTreeMap;\nuse std::env;\n\nuse futures_util::TryStreamExt;\nuse lancedb::arrow::arrow_array::{Array, Float32Array, RecordBatch, UInt64Array};\nuse lancedb::index::scalar::FullTextSearchQuery;\nuse lancedb::query::{ExecutableQuery, QueryBase};\nuse lancedb::DistanceType;\n\n#[derive(Clone, Copy)]\nstruct ComponentHit {\n    row_id: u64,\n    score: f32,\n}\n\n#[derive(Default)]\nstruct FusedHit {\n    relevance: f64,\n    vector_rank: Option<usize>,\n    fts_rank: Option<usize>,\n    vector_score: Option<f32>,\n    fts_score: Option<f32>,\n}\n\nfn component_hits(batches: &[RecordBatch], score_column: &str) -> Vec<ComponentHit> {\n    let mut hits = Vec::new();\n    for batch in batches {\n        let row_ids = batch\n            .column_by_name(\"_rowid\")\n            .expect(\"LanceDB component results include _rowid\")\n            .as_any()\n            .downcast_ref::<UInt64Array>()\n            .expect(\"LanceDB _rowid is UInt64\");\n        let scores = batch\n            .column_by_name(score_column)\n            .expect(\"LanceDB component results include their score\")\n            .as_any()\n            .downcast_ref::<Float32Array>()\n            .expect(\"LanceDB component scores are Float32\");\n        for row in 0..batch.num_rows() {\n            assert!(!row_ids.is_null(row), \"LanceDB returned a null _rowid\");\n            assert!(!scores.is_null(row), \"LanceDB returned a null component score\");\n            let score = scores.value(row);\n            assert!(score.is_finite(), \"LanceDB returned a non-finite component score\");\n            hits.push(ComponentHit {\n                row_id: row_ids.value(row),\n                score,\n            });\n        }\n    }\n    hits\n}\n\nfn optional_rank(value: Option<usize>) -> String {\n    value.map_or_else(|| \"null\".to_owned(), |value| value.to_string())\n}\n\nfn optional_score(value: Option<f32>) -> String {\n    value.map_or_else(|| \"null\".to_owned(), |value| value.to_string())\n}\n\n#[tokio::main]\nasync fn main() -> Result<(), Box<dyn std::error::Error>> {\n",
    );
    push_rust_open_table(&mut code, config, resolved_dataset);
    writeln!(
        code,
        "    let top_k = {}_usize;\n    let rrf_rank_constant = {rank_constant}_u32;\n    let query_vector: Vec<f32> = vec![{vector}];\n    let mut vector_query = table\n        .query()\n        .nearest_to(query_vector)?\n        .column({vector_field})\n        .distance_type({metric})\n        .limit(top_k)\n        .with_row_id();",
        config.top_k
    )
    .expect("writing to a String cannot fail");
    if config.execution == ExecutionMode::Exact {
        code.push_str("    vector_query = vector_query.bypass_vector_index();\n");
    } else {
        code.push_str("    // Approximate vector search is requested; LanceDB uses a flat search when no index exists.\n");
    }
    writeln!(
        code,
        "    let mut fts_query = table\n        .query()\n        .full_text_search(FullTextSearchQuery::new({text}.into()).with_column({field}.into())?)\n        .limit(top_k)\n        .with_row_id();"
    )
    .expect("writing to a String cannot fail");
    push_rust_filter(
        &mut code,
        &["vector_query", "fts_query"],
        config.filters.first(),
    );
    code.push_str(
        r#"    let vector_batches = vector_query
        .execute()
        .await?
        .try_collect::<Vec<_>>()
        .await?;
    let fts_batches = fts_query
        .execute()
        .await?
        .try_collect::<Vec<_>>()
        .await?;
    let vector_hits = component_hits(&vector_batches, "_distance");
    let fts_hits = component_hits(&fts_batches, "_score");
    let mut fused = BTreeMap::<u64, FusedHit>::new();
    for (index, hit) in vector_hits.into_iter().enumerate() {
        let rank = index + 1;
        let evidence = fused.entry(hit.row_id).or_default();
        evidence.relevance += 1.0 / (f64::from(rrf_rank_constant) + rank as f64);
        evidence.vector_rank = Some(rank);
        evidence.vector_score = Some(hit.score);
    }
    for (index, hit) in fts_hits.into_iter().enumerate() {
        let rank = index + 1;
        let evidence = fused.entry(hit.row_id).or_default();
        evidence.relevance += 1.0 / (f64::from(rrf_rank_constant) + rank as f64);
        evidence.fts_rank = Some(rank);
        evidence.fts_score = Some(hit.score);
    }
    let mut ordered = fused.into_iter().collect::<Vec<_>>();
    ordered.sort_by(|(left_id, left), (right_id, right)| {
        right
            .relevance
            .total_cmp(&left.relevance)
            .then_with(|| left_id.cmp(right_id))
    });
    ordered.truncate(top_k);
    for (index, (row_id, evidence)) in ordered.into_iter().enumerate() {
        let rank = index + 1;
        println!(
            "{{\"rank\":{rank},\"_rowid\":{row_id},\"_relevance_score\":{},\"_vector_rank\":{},\"_fts_rank\":{},\"_vector_score\":{},\"_fts_score\":{}}}",
            evidence.relevance,
            optional_rank(evidence.vector_rank),
            optional_rank(evidence.fts_rank),
            optional_score(evidence.vector_score),
            optional_score(evidence.fts_score),
        );
    }
    Ok(())
}
"#,
    );
    Ok(code)
}

fn metric_name(config: &SearchConfig) -> &'static str {
    match config.metric.expect("validated metric") {
        VectorMetric::Euclidean => "l2",
        VectorMetric::Cosine => "cosine",
        VectorMetric::DotProduct => "dot",
    }
}

fn rust_metric(config: &SearchConfig) -> &'static str {
    match config.metric.expect("validated metric") {
        VectorMetric::Euclidean => "DistanceType::L2",
        VectorMetric::Cosine => "DistanceType::Cosine",
        VectorMetric::DotProduct => "DistanceType::Dot",
    }
}

fn filter_label(filter: Option<&FilterSpec>) -> &'static str {
    match filter.map(|filter| filter.stage) {
        Some(FilterStage::PreFilter) => "pre_filter",
        Some(FilterStage::PostFilter) => "post_filter",
        None => "none",
    }
}

fn number_list(values: &[f64], separator: &str) -> String {
    let mut out = String::with_capacity(values.len().saturating_mul(12 + separator.len()));
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            out.push_str(separator);
        }
        write!(out, "{value}").expect("writing to a String cannot fail");
    }
    out
}

fn rust_number_list(values: &[f64]) -> String {
    let mut out = String::with_capacity(values.len().saturating_mul(14));
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            out.push_str(", ");
        }
        let start = out.len();
        write!(out, "{value}").expect("writing to a String cannot fail");
        if !out[start..].contains(['.', 'e', 'E']) {
            out.push_str(".0");
        }
    }
    out
}

fn python_string(value: &str) -> Result<String> {
    json_literal(value)
}

fn json_literal(value: &str) -> Result<String> {
    let mut encoded = serde_json::to_string(value)?;
    if encoded.contains('\u{2028}') {
        encoded = encoded.replace('\u{2028}', "\\u2028");
    }
    if encoded.contains('\u{2029}') {
        encoded = encoded.replace('\u{2029}', "\\u2029");
    }
    Ok(encoded)
}

fn rust_string_literal(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len() + 2);
    encoded.push('"');
    for character in value.chars() {
        encoded.extend(character.escape_default());
    }
    encoded.push('"');
    encoded
}
