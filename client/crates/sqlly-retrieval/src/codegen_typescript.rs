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
    if let Some(meta) = &config.reranker_metadata {
        writeln!(code, "// {}", reranker_comment(meta)).expect("writing to a String cannot fail");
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

fn push_typescript_vector_params(code: &mut String, var: &str, params: &ExportedVectorParams) {
    if let Some(nprobes) = params.nprobes {
        writeln!(code, "{var} = {var}.nprobes({nprobes});")
            .expect("writing to a String cannot fail");
    }
    if let Some(refine_factor) = params.refine_factor {
        writeln!(code, "{var} = {var}.refineFactor({refine_factor});")
            .expect("writing to a String cannot fail");
    }
    if let Some(ef) = params.ef {
        writeln!(code, "{var} = {var}.ef({ef});").expect("writing to a String cannot fail");
    }
    if params.fast_search {
        writeln!(code, "{var} = {var}.fastSearch();").expect("writing to a String cannot fail");
    }
    if let Some((lower, upper)) = params.distance_range {
        let lower_s = lower.map_or_else(|| "undefined".to_owned(), |v| format!("{v}"));
        let upper_s = upper.map_or_else(|| "undefined".to_owned(), |v| format!("{v}"));
        writeln!(code, "{var} = {var}.distanceRange({lower_s}, {upper_s});")
            .expect("writing to a String cannot fail");
    }
}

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
    let vector_params = parse_exported_vector_params(config).expect("validated index params");
    if config.execution == ExecutionMode::Exact {
        code.push_str("query = query.bypassVectorIndex();\n");
    } else {
        code.push_str("// Approximate search is requested; LanceDB uses a flat search when no index exists.\n");
    }
    push_typescript_vector_params(&mut code, "query", &vector_params);
    push_typescript_filter(&mut code, &["query"], config.filters.first(), true)?;
    code.push_str(TS_ROW_ID_HELPER);
    code.push_str("\nconst results = (await query.toArray()) as SearchRow[];\nconst projection = results.map((row, index) => ({\n  rank: index + 1,\n  _rowid: rowId(row).toString(),\n}));\nconsole.log(JSON.stringify(projection));\n");
    Ok(code)
}

fn push_typescript_rerank_helper(
    code: &mut String,
    meta: &RerankerMetadata,
    query_literal: &str,
) -> Result<()> {
    let endpoint = json_literal(reranker_endpoint(meta))?;
    let model = json_literal(&meta.model)?;
    let top_n = meta
        .top_n
        .map_or_else(|| "undefined".to_owned(), |n| n.to_string());
    writeln!(
        code,
        "\ninterface RerankResponseItem {{\n  index: number;\n  relevance_score?: number;\n  score?: number;\n}}\n\nasync function rerankResults<T extends Record<string, unknown>>(\n  rows: T[],\n  texts: string[],\n): Promise<Array<T & {{ rank: number; _rerank_score: number }}>> {{\n  if (rows.length === 0) {{\n    return [];\n  }}\n  const topN: number | undefined = {top_n};\n  const payload: Record<string, unknown> = {{\n    model: {model},\n    query: {query_literal},\n    documents: texts,\n  }};\n  if (topN !== undefined) {{\n    payload[\"top_n\"] = topN;\n  }}\n  const headers: Record<string, string> = {{ \"Content-Type\": \"application/json\" }};\n  const apiKey = process.env[\"SQLLY_RERANKER_API_KEY\"];\n  if (apiKey !== undefined && apiKey.trim().length > 0) {{\n    headers[\"Authorization\"] = `Bearer ${{apiKey.trim()}}`;\n  }}\n  const response = await fetch({endpoint}, {{\n    method: \"POST\",\n    headers,\n    body: JSON.stringify(payload),\n  }});\n  if (!response.ok) {{\n    throw new Error(`Reranker returned HTTP ${{response.status}}`);\n  }}\n  const parsed = (await response.json()) as\n    | RerankResponseItem[]\n    | {{ results?: RerankResponseItem[]; data?: RerankResponseItem[] }};\n  const rawItems = Array.isArray(parsed)\n    ? parsed\n    : (parsed.results ?? parsed.data ?? []);\n  const sorted = [...rawItems].sort((a, b) => {{\n    const scoreA = a.relevance_score ?? a.score ?? 0;\n    const scoreB = b.relevance_score ?? b.score ?? 0;\n    return scoreB - scoreA || a.index - b.index;\n  }});\n  const limited = topN !== undefined ? sorted.slice(0, topN) : sorted;\n  const reordered: Array<T & {{ rank: number; _rerank_score: number }}> = [];\n  for (const item of limited) {{\n    const row = rows[item.index];\n    if (row !== undefined) {{\n      reordered.push({{\n        ...row,\n        rank: reordered.length + 1,\n        _rerank_score: item.relevance_score ?? item.score ?? 0,\n      }});\n    }}\n  }}\n  return reordered;\n}}"
    )
    .expect("writing to a String cannot fail");
    Ok(())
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
    if let Some(meta) = &config.reranker_metadata {
        push_typescript_rerank_helper(&mut code, meta, &text)?;
        writeln!(
            code,
            "\nconst results = (await query.toArray()) as SearchRow[];\nconst projection = results.map((row, index) => ({{\n  rank: index + 1,\n  _rowid: rowId(row).toString(),\n  _score: componentScore(row, \"_score\"),\n}}));\nconst texts = results.map((row) => String(row[{field}] ?? \"\"));\nconst reranked = await rerankResults(projection, texts);\nconsole.log(JSON.stringify(reranked));"
        )
        .expect("writing to a String cannot fail");
    } else {
        code.push_str("\nconst results = (await query.toArray()) as SearchRow[];\nconst projection = results.map((row, index) => ({\n  rank: index + 1,\n  _rowid: rowId(row).toString(),\n  _score: componentScore(row, \"_score\"),\n}));\nconsole.log(JSON.stringify(projection));\n");
    }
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
    let strategy = config.effective_fusion_strategy();
    let mut code = match strategy {
        HybridFusionStrategy::Rrf => {
            let FusionConfig::ReciprocalRankFusion { rank_constant } =
                config.fusion.expect("validated fusion");
            let mut out = typescript_preamble(
                config,
                resolved_dataset,
                "hybrid_rrf_independently_measured",
                Some(
                    "RRF: one-based ranks from independent top-K components; score ties use ascending _rowid.",
                ),
            )?;
            writeln!(
                out,
                "const topK = {};\nconst rrfRankConstant = {rank_constant};\nconst queryVector = new Float32Array([{vector}]);\nlet vectorQuery = table\n  .vectorSearch(queryVector)\n  .column({vector_field})\n  .distanceType({metric})\n  .limit(topK)\n  .withRowId();",
                config.top_k,
            )
            .expect("writing to a String cannot fail");
            out
        }
        HybridFusionStrategy::Linear => {
            let vector_weight = f64::from(config.effective_linear_weight());
            let fts_weight = 1.0 - vector_weight;
            let comment = format!(
                "Linear fusion: min-max normalized vector similarity (weight={vector_weight}) and FTS score (weight={fts_weight}); score ties use ascending _rowid."
            );
            let mut out = typescript_preamble(
                config,
                resolved_dataset,
                "hybrid_linear_independently_measured",
                Some(&comment),
            )?;
            writeln!(
                out,
                "const topK = {};\nconst vectorWeight = {vector_weight};\nconst ftsWeight = 1 - vectorWeight;\nconst queryVector = new Float32Array([{vector}]);\nlet vectorQuery = table\n  .vectorSearch(queryVector)\n  .column({vector_field})\n  .distanceType({metric})\n  .limit(topK)\n  .withRowId();",
                config.top_k,
            )
            .expect("writing to a String cannot fail");
            out
        }
    };
    let vector_params = parse_exported_vector_params(config).expect("validated index params");
    if config.execution == ExecutionMode::Exact {
        code.push_str("vectorQuery = vectorQuery.bypassVectorIndex();\n");
    } else {
        code.push_str("// Approximate vector search is requested; LanceDB uses a flat search when no index exists.\n");
    }
    push_typescript_vector_params(&mut code, "vectorQuery", &vector_params);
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
    if let Some(meta) = &config.reranker_metadata {
        push_typescript_rerank_helper(&mut code, meta, &text)?;
    }
    match strategy {
        HybridFusionStrategy::Rrf => {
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
"#,
            );
        }
        HybridFusionStrategy::Linear => {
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

function minMax(values: number[]): [number, number] | null {
  if (values.length === 0) {
    return null;
  }
  let lo = values[0];
  let hi = values[0];
  for (const v of values) {
    if (v < lo) lo = v;
    if (v > hi) hi = v;
  }
  return [lo, hi];
}

function normalizeDistanceToSimilarity(distance: number, range: [number, number] | null): number {
  if (range === null) return 0;
  const span = range[1] - range[0];
  if (span <= 1e-12) return 1;
  return Math.max(0, Math.min(1, 1 - (distance - range[0]) / span));
}

function normalizeScore(score: number, range: [number, number] | null): number {
  if (range === null) return 0;
  const span = range[1] - range[0];
  if (span <= 1e-12) return 1;
  return Math.max(0, Math.min(1, (score - range[0]) / span));
}

const vectorResults = (await vectorQuery.toArray()) as SearchRow[];
const ftsResults = (await ftsQuery.toArray()) as SearchRow[];
const vecRange = minMax(vectorResults.map((row) => componentScore(row, "_distance")));
const ftsRange = minMax(ftsResults.map((row) => componentScore(row, "_score")));
const fused = new Map<bigint, FusedHit>();
for (const [index, row] of vectorResults.entries()) {
  const rank = index + 1;
  const id = rowId(row);
  const evidence = fused.get(id) ?? blankEvidence();
  evidence.vectorRank = rank;
  evidence.vectorScore = componentScore(row, "_distance");
  fused.set(id, evidence);
}
for (const [index, row] of ftsResults.entries()) {
  const rank = index + 1;
  const id = rowId(row);
  const evidence = fused.get(id) ?? blankEvidence();
  evidence.ftsRank = rank;
  evidence.ftsScore = componentScore(row, "_score");
  fused.set(id, evidence);
}
for (const evidence of fused.values()) {
  const vecSim =
    evidence.vectorScore !== null
      ? normalizeDistanceToSimilarity(evidence.vectorScore, vecRange)
      : 0;
  const ftsSim =
    evidence.ftsScore !== null ? normalizeScore(evidence.ftsScore, ftsRange) : 0;
  evidence.relevance = vectorWeight * vecSim + ftsWeight * ftsSim;
}
"#,
            );
        }
    }
    code.push_str(
        r#"const ordered = Array.from(fused.entries());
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
"#,
    );
    if config.reranker_metadata.is_some() {
        writeln!(
            code,
            "const textsById = new Map<string, string>();\nfor (const row of [...vectorResults, ...ftsResults]) {{\n  const id = rowId(row).toString();\n  if (!textsById.has(id)) {{\n    textsById.set(id, String(row[{field}] ?? \"\"));\n  }}\n}}\nconst texts = results.map((item) => textsById.get(item._rowid) ?? \"\");\nconst reranked = await rerankResults(results, texts);\nconsole.log(JSON.stringify(reranked));"
        )
        .expect("writing to a String cannot fail");
    } else {
        code.push_str("console.log(JSON.stringify(results));\n");
    }
    Ok(code)
}
