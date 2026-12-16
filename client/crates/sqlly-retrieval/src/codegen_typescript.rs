//! TypeScript (LanceDB Node SDK) code for vector, full-text and hybrid searches.

use super::*;

pub(super) fn typescript_code(
    config: &SearchConfig,
    resolved_dataset: &ResolvedDataset,
    vector: Option<&[f64]>,
) -> Result<String> {
    match config.mode {
        SearchMode::RawVector => typescript_vector_code(
            config,
            resolved_dataset,
            vector.expect("validated raw query vector"),
        ),
        SearchMode::FullText => typescript_full_text_code(config, resolved_dataset),
        SearchMode::Hybrid => typescript_hybrid_code(
            config,
            resolved_dataset,
            vector.expect("validated hybrid query vector"),
        ),
        SearchMode::TextToVector | SearchMode::SimilarToRow => {
            unreachable!("unsupported modes return before code generation")
        }
    }
}

fn typescript_preamble(
    config: &SearchConfig,
    resolved_dataset: &ResolvedDataset,
    search_mode: &str,
    extra_comment: Option<&str>,
) -> Result<String> {
    let table = json_literal(&config.dataset.table)?;
    let mut options = format!("version: {}", resolved_dataset.version);
    if let Some(branch) = &config.dataset.branch {
        write!(options, ", branch: {}", json_literal(branch)?)
            .expect("writing to a String cannot fail");
    }
    let mut code = format!(
        "// Dependency: {TYPESCRIPT_DEPENDENCY_GUIDANCE}\n// Requires Node.js 22 or newer.\n// Set SQLLY_LANCEDB_URI to a local path or a credential-free URI. Supply credentials through your secret store, never this file.\n// Resolved dataset version: {}\n// Filter semantics: {}\n// Search mode: {search_mode}\n",
        resolved_dataset.version,
        filter_label(config.filters.first()),
    );
    if let Some(comment) = extra_comment {
        writeln!(code, "// {comment}").expect("writing to a String cannot fail");
    }
    writeln!(
        code,
        "// Stable identity: _rowid at the resolved dataset version.\n// Runtime execution was not performed by SQLLY's code generator.\nimport * as lancedb from \"@lancedb/lancedb\";\n\ndeclare const process: {{\n  env: Record<string, string | undefined>;\n}};\n\nconst databaseUri = process.env[\"SQLLY_LANCEDB_URI\"];\nif (databaseUri === undefined) {{\n  throw new Error(\"Set SQLLY_LANCEDB_URI\");\n}}\nconst db = await lancedb.connect(databaseUri);\nconst table = await db.openTable({table}, undefined, {{ {options} }});"
    )
    .expect("writing to a String cannot fail");
    Ok(code)
}

fn push_typescript_filter(
    code: &mut String,
    query_vars: &[&str],
    filter: Option<&FilterSpec>,
    allow_postfilter: bool,
) -> Result<()> {
    let Some(filter) = filter else {
        return Ok(());
    };
    let expression = json_literal(&filter.expression)?;
    for var in query_vars {
        writeln!(code, "{var} = {var}.where({expression});")
            .expect("writing to a String cannot fail");
    }
    if allow_postfilter && filter.stage == FilterStage::PostFilter {
        for var in query_vars {
            writeln!(code, "{var} = {var}.postfilter();").expect("writing to a String cannot fail");
        }
    }
    Ok(())
}

const TS_ROW_ID_HELPER: &str = "type SearchRow = Record<string, unknown>;\n\nfunction rowId(row: SearchRow): bigint {\n  const value = row[\"_rowid\"];\n  if (typeof value !== \"bigint\") {\n    throw new Error(\"LanceDB did not return a bigint _rowid\");\n  }\n  return value;\n}\n";

const TS_COMPONENT_SCORE_HELPER: &str = "\nfunction componentScore(row: SearchRow, column: string): number {\n  const value = row[column];\n  if (typeof value !== \"number\" || !Number.isFinite(value)) {\n    throw new Error(`LanceDB did not return a finite ${column}`);\n  }\n  return value;\n}\n";

pub(super) fn typescript_vector_code(
    config: &SearchConfig,
    resolved_dataset: &ResolvedDataset,
    vector: &[f64],
) -> Result<String> {
    let vector_field = json_literal(config.vector_field.as_deref().expect("validated field"))?;
    let metric = json_literal(metric_name(config))?;
    let vector = number_list(vector, ", ");
    let mut code = typescript_preamble(config, resolved_dataset, "raw_vector", None)?;
    writeln!(
        code,
        "const queryVector = new Float32Array([{vector}]);\nlet query = table\n  .vectorSearch(queryVector)\n  .column({vector_field})\n  .distanceType({metric})\n  .limit({})\n  .withRowId();",
        config.top_k,
    )
    .expect("writing to a String cannot fail");
    if config.execution == ExecutionMode::Exact {
        code.push_str("query = query.bypassVectorIndex();\n");
    } else {
        code.push_str("// Approximate search is requested; LanceDB uses a flat search when no index exists.\n");
    }
    push_typescript_filter(&mut code, &["query"], config.filters.first(), true)?;
    code.push_str(TS_ROW_ID_HELPER);
    code.push_str("\nconst results = (await query.toArray()) as SearchRow[];\nconst projection = results.map((row, index) => ({\n  rank: index + 1,\n  _rowid: rowId(row).toString(),\n}));\nconsole.log(JSON.stringify(projection));\n");
    Ok(code)
}

pub(super) fn typescript_full_text_code(
    config: &SearchConfig,
    resolved_dataset: &ResolvedDataset,
) -> Result<String> {
    let SearchInput::Text(text) = &config.input else {
        unreachable!("validated full-text input")
    };
    let text = json_literal(text)?;
    let field = json_literal(&config.fts_fields[0])?;
    let mut code = typescript_preamble(config, resolved_dataset, "full_text", None)?;
    writeln!(
        code,
        "let query = table\n  .query()\n  .fullTextSearch({text}, {{ columns: {field} }})\n  .limit({})\n  .withRowId();",
        config.top_k,
    )
    .expect("writing to a String cannot fail");
    push_typescript_filter(&mut code, &["query"], config.filters.first(), false)?;
    code.push_str(TS_ROW_ID_HELPER);
    code.push_str(TS_COMPONENT_SCORE_HELPER);
    code.push_str("\nconst results = (await query.toArray()) as SearchRow[];\nconst projection = results.map((row, index) => ({\n  rank: index + 1,\n  _rowid: rowId(row).toString(),\n  _score: componentScore(row, \"_score\"),\n}));\nconsole.log(JSON.stringify(projection));\n");
    Ok(code)
}

pub(super) fn typescript_hybrid_code(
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
    let metric = json_literal(metric_name(config))?;
    let vector = number_list(vector, ", ");
    let FusionConfig::ReciprocalRankFusion { rank_constant } =
        config.fusion.expect("validated fusion");
    let mut code = typescript_preamble(
        config,
        resolved_dataset,
        "hybrid_rrf_independently_measured",
        Some(
            "RRF: one-based ranks from independent top-K components; score ties use ascending _rowid.",
        ),
    )?;
    writeln!(
        code,
        "const topK = {};\nconst rrfRankConstant = {rank_constant};\nconst queryVector = new Float32Array([{vector}]);\nlet vectorQuery = table\n  .vectorSearch(queryVector)\n  .column({vector_field})\n  .distanceType({metric})\n  .limit(topK)\n  .withRowId();",
        config.top_k,
    )
    .expect("writing to a String cannot fail");
    if config.execution == ExecutionMode::Exact {
        code.push_str("vectorQuery = vectorQuery.bypassVectorIndex();\n");
    } else {
        code.push_str("// Approximate vector search is requested; LanceDB uses a flat search when no index exists.\n");
    }
    writeln!(
        code,
        "let ftsQuery = table\n  .query()\n  .fullTextSearch({text}, {{ columns: {field} }})\n  .limit(topK)\n  .withRowId();"
    )
    .expect("writing to a String cannot fail");
    push_typescript_filter(
        &mut code,
        &["vectorQuery", "ftsQuery"],
        config.filters.first(),
        false,
    )?;
    code.push_str(TS_ROW_ID_HELPER);
    code.push_str(TS_COMPONENT_SCORE_HELPER);
    code.push_str(
        r#"
interface FusedHit {
  relevance: number;
  vectorRank: number | null;
  ftsRank: number | null;
  vectorScore: number | null;
  ftsScore: number | null;
}

function blankEvidence(): FusedHit {
  return {
    relevance: 0,
    vectorRank: null,
    ftsRank: null,
    vectorScore: null,
    ftsScore: null,
  };
}

const vectorResults = (await vectorQuery.toArray()) as SearchRow[];
const ftsResults = (await ftsQuery.toArray()) as SearchRow[];
const fused = new Map<bigint, FusedHit>();
for (const [index, row] of vectorResults.entries()) {
  const rank = index + 1;
  const id = rowId(row);
  const evidence = fused.get(id) ?? blankEvidence();
  evidence.relevance += 1 / (rrfRankConstant + rank);
  evidence.vectorRank = rank;
  evidence.vectorScore = componentScore(row, "_distance");
  fused.set(id, evidence);
}
for (const [index, row] of ftsResults.entries()) {
  const rank = index + 1;
  const id = rowId(row);
  const evidence = fused.get(id) ?? blankEvidence();
  evidence.relevance += 1 / (rrfRankConstant + rank);
  evidence.ftsRank = rank;
  evidence.ftsScore = componentScore(row, "_score");
  fused.set(id, evidence);
}
const ordered = Array.from(fused.entries());
ordered.sort(
  (left, right) =>
    right[1].relevance - left[1].relevance ||
    (left[0] < right[0] ? -1 : left[0] > right[0] ? 1 : 0),
);
const results = ordered.slice(0, topK).map(([rowId, evidence], index) => ({
  rank: index + 1,
  _rowid: rowId.toString(),
  _relevance_score: evidence.relevance,
  _vector_rank: evidence.vectorRank,
  _fts_rank: evidence.ftsRank,
  _vector_score: evidence.vectorScore,
  _fts_score: evidence.ftsScore,
}));
console.log(JSON.stringify(results));
"#,
    );
    Ok(code)
}
