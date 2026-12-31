//! Lightweight, local KQL lint: problems that can be told from the text and
//! the loaded schema alone, each with a severity, a stable code, a message
//! and the evidence behind it. Quick fixes are offered only where the fix
//! keeps the query's meaning, or say plainly that it changes it.
//!
//! | code   | what |
//! |--------|------|
//! | KQL001 | unknown table, function or `let` name at a source |
//! | KQL002 | unknown column (only when the stage's columns are known exactly) |
//! | KQL003 | aggregation function outside `summarize` / `make-series` |
//! | KQL004 | large table summarized or joined with no time filter first |
//! | KQL005 | `join` without an explicit `kind` (defaults to `innerunique`) |
//! | KQL006 | `contains` on a whole term where the indexed `has` would do |
//! | KQL007 | `col == "v"` where sampled values match `v` only ignoring case ([`case_hints`]) |
//! | KQL008 | a line that starts with `\|` after a blank line, where other tools end the query |
//! | KQL009 | a stage operator (`where`, `project`, …) written as an operand, with no `\|` before it |
//! | KQL010 | an operator, function, statement, plugin or command the connected service does not run |
//! | KQL011 | a `let` nothing uses |
//! | KQL012 | `sort` then `take`, which is `top` |
//! | KQL013 | `== long(null)`, which finds no nulls |
//! | KQL014 | `tolower(col) == "x"` where `=~` would do |
//! | KQL015 | a `let` with no `;` after it |
//! | KQL016 | a deprecated function name |
//! | KQL017 | a ratio of two whole numbers, which drops the fraction |
//! | KQL018 | a `let` name used by a later query of the script |
//! | KQL019 | `search` or `union *` over every table |
//! | KQL020 | `take` then `sort`, which sorts arbitrary rows |

use sqlly_lang::kql::lexer::TokenKind;

use super::analysis::{
    Env, Parsed, PipelineScopes, Scope, StageSpan, all_pipelines, parsed, tuple_names,
};
use super::schema::{KqlSchema, KqlType};
use super::vocabulary::{
    BAG_EXPANSION_KINDS, JOIN_KINDS, PARSE_KINDS, PLUGINS, RENDER_CHARTS, RENDER_KINDS,
    RENDER_PROPERTIES, UNION_KINDS, WORD_OPERATORS, vocabulary,
};

/// A table at or above this many rows counts as large for KQL004.
pub const LARGE_TABLE_ROWS: u64 = 10_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum KqlSeverity {
    Info,
    Warning,
    Error,
}

/// One text edit of a quick fix: replace `[start, end)` with `text`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KqlEdit {
    pub start: usize,
    pub end: usize,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KqlQuickFix {
    pub title: String,
    pub edits: Vec<KqlEdit>,
    /// True when applying the fix changes which rows the query returns; the
    /// editor must say so and never apply it without the user choosing it.
    pub changes_semantics: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KqlDiagnostic {
    pub start: usize,
    pub end: usize,
    pub severity: KqlSeverity,
    pub code: &'static str,
    pub message: String,
    /// Why the lint believes it: what was checked against what.
    pub evidence: String,
    pub fix: Option<KqlQuickFix>,
}

/// Diagnostics for the whole script, in text order.
pub fn diagnostics(text: &str, schema: &KqlSchema) -> Vec<KqlDiagnostic> {
    let text = &*super::kql_text(text);
    let p = parsed(text);
    // One analysis serves the whole pass (and `case_hints`, hover and the
    // error fixes after it): the pipelines and every name the script binds.
    let analysis = all_pipelines(text, schema);
    let mut env = Env::new(text, &p, schema);
    env.lets = analysis.lets.clone();
    let mut out = Vec::new();
    for pipeline in &analysis.pipelines {
        lint_pipeline(&env, &p, pipeline, &mut out);
    }
    super::rules::lint(&env, &p, &analysis, &mut out);
    orphaned_pipes(text, &p, &mut out);
    out.sort_by_key(|d| (d.start, d.end));
    out.dedup_by(|a, b| a.start == b.start && a.code == b.code);
    out
}

/// KQL008: a line that starts with `|` after a blank line. SQLLY runs the
/// pipeline as one query, but other Kusto tools end the query at the blank
/// line. With nothing before the `|` there is no query at all.
fn orphaned_pipes(text: &str, p: &Parsed, out: &mut Vec<KqlDiagnostic>) {
    let blocks = super::query_blocks(text);
    let mut depth = 0i32;
    for (i, t) in p.toks.iter().enumerate() {
        match t.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                depth = (depth - 1).max(0);
            }
            _ => {}
        }
        if t.kind != TokenKind::Pipe || depth > 0 {
            continue;
        }
        // The pipe has to be the first token of its block.
        let block = blocks.partition_point(|b| b.0 <= t.start).checked_sub(1);
        let Some(block) = block.filter(|&n| {
            i.checked_sub(1)
                .is_none_or(|before| p.toks[before].start < blocks[n].0)
        }) else {
            continue;
        };
        let start = blocks[block].0;
        let continues = i
            .checked_sub(1)
            .is_some_and(|before| p.toks[before].kind != TokenKind::Semicolon);
        if !continues {
            out.push(KqlDiagnostic {
                start: t.start,
                end: t.end,
                severity: KqlSeverity::Error,
                code: "KQL008",
                message: "A query cannot start with |; put a table or expression before it.".into(),
                evidence: "nothing comes before the | in this query".into(),
                fix: None,
            });
            continue;
        }
        out.push(KqlDiagnostic {
            start: t.start,
            end: t.end,
            severity: KqlSeverity::Info,
            code: "KQL008",
            message: "SQLLY still runs this pipeline as one query, but other Kusto tools end the query at the blank line above.".into(),
            evidence: "blank lines separate queries in other Kusto tools".into(),
            // Comment-only blocks are not in `blocks`, so the gap can hold
            // one; the fix is offered only when the gap is blank, so it
            // never deletes a comment.
            fix: block
                .checked_sub(1)
                .map(|previous| blocks[previous].1)
                .filter(|&end| text[end..start].trim().is_empty())
                .map(|end| KqlQuickFix {
                    title: "Remove the blank line".into(),
                    edits: vec![KqlEdit {
                        start: end,
                        end: start,
                        text: "\n".into(),
                    }],
                    changes_semantics: false,
                }),
        });
    }
}

fn lint_pipeline(
    env: &Env<'_>,
    p: &Parsed,
    pipeline: &PipelineScopes,
    out: &mut Vec<KqlDiagnostic>,
) {
    let Some(source) = pipeline.stages.first() else {
        return;
    };
    unknown_source(env, source, out);
    missing_time_filter(env, pipeline, out);
    // `find … where … project …` and the graph operators take stage words
    // as their own clauses, with no pipe before them.
    let clause_words =
        |operator: &str| matches!(operator, "find" | "search") || operator.starts_with("graph");
    for stage in &pipeline.stages {
        if clause_words(&stage.operator) {
            continue;
        }
        stage_word_as_operand(env, stage, &pipeline.scopes[stage.index], out);
    }
    for stage in pipeline.stages.iter().skip(1) {
        let input = &pipeline.scopes[stage.index];
        match stage.operator.as_str() {
            "join" => join_kind(env, stage, out),
            "where" | "filter" => contains_vs_has(env, stage, out),
            _ => {}
        }
        aggregates_outside_summarize(env, stage, out);
        unknown_columns(env, p, stage, input, out);
    }
}

fn unknown_source(env: &Env<'_>, stage: &StageSpan, out: &mut Vec<KqlDiagnostic>) {
    if env.schema.is_empty() || stage.first >= stage.end {
        return;
    }
    let t = &env.toks[stage.first];
    if t.kind != TokenKind::Ident
        || env
            .toks
            .get(stage.first + 1)
            .is_some_and(|n| matches!(n.kind, TokenKind::LParen | TokenKind::Dot))
    {
        return;
    }
    let name = t.text(env.text);
    let keyword = matches!(
        name.to_ascii_lowercase().as_str(),
        "union"
            | "range"
            | "print"
            | "datatable"
            | "search"
            | "find"
            | "materialize"
            | "externaldata"
            | "cluster"
            | "database"
            | "evaluate"
            | "macro-expand"
            | "entity_group"
            // `let on = true;`
            | "true"
            | "false"
            | "null"
    );
    if keyword || env.lets.contains_key(name) {
        return;
    }
    match env.schema.table(name) {
        Some(found) if found.name == name => {}
        Some(found) => out.push(KqlDiagnostic {
            start: t.start,
            end: t.end,
            severity: KqlSeverity::Error,
            code: "KQL001",
            message: format!(
                "Table names are case-sensitive: did you mean '{}'?",
                found.name
            ),
            evidence: format!(
                "'{}' exists in database {}",
                found.name, env.schema.database
            ),
            fix: Some(KqlQuickFix {
                title: format!("Change to {}", found.name),
                edits: vec![KqlEdit {
                    start: t.start,
                    end: t.end,
                    text: super::complete::quote_name(&found.name),
                }],
                changes_semantics: false,
            }),
        }),
        None => out.push(KqlDiagnostic {
            start: t.start,
            end: t.end,
            severity: KqlSeverity::Warning,
            code: "KQL001",
            message: format!("Unknown table or function '{name}'."),
            evidence: format!(
                "not among the {} tables, views and functions loaded for database {}",
                env.schema.tables.len(),
                env.schema.database
            ),
            fix: None,
        }),
    }
}

fn join_kind(env: &Env<'_>, stage: &StageSpan, out: &mut Vec<KqlDiagnostic>) {
    // Among the parameters only, however many hints there are: the right side
    // may have a column called `kind`.
    let has_kind = (stage.first + 1..stage.end)
        .take_while(|&i| {
            env.toks[i].kind != TokenKind::LParen && !env.tok_text(i).eq_ignore_ascii_case("on")
        })
        .any(|i| {
            env.toks[i].kind == TokenKind::Ident && env.tok_text(i).eq_ignore_ascii_case("kind")
        });
    if has_kind {
        return;
    }
    let t = &env.toks[stage.first];
    out.push(KqlDiagnostic {
        start: t.start,
        end: t.end,
        severity: KqlSeverity::Info,
        code: "KQL005",
        message: "This join uses the default kind, innerunique, which keeps one left row per key before matching.".into(),
        evidence: "no kind= after join".into(),
        fix: Some(KqlQuickFix {
            title: "Make the default explicit: kind=innerunique".into(),
            edits: vec![KqlEdit {
                start: t.end,
                end: t.end,
                text: " kind=innerunique".into(),
            }],
            changes_semantics: false,
        }),
    });
}

/// Operators that only ever start a pipeline stage.
const STAGE_WORDS: &[&str] = &[
    "where",
    "filter",
    "project",
    "extend",
    "summarize",
    "take",
    "sort",
    "order",
    "top",
    "join",
    "distinct",
];

/// KQL009: a stage operator right after an operand inside a stage, at the
/// stage's own nesting level (`… and Ev where State == "`): the `|` that
/// would start its stage is missing, so Kusto reads it as part of the
/// expression and rejects the query.
fn stage_word_as_operand(
    env: &Env<'_>,
    stage: &StageSpan,
    input: &Scope,
    out: &mut Vec<KqlDiagnostic>,
) {
    let mut depth = 0i32;
    for i in stage.first + 1..stage.end {
        let t = &env.toks[i];
        match t.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => {
                depth += 1;
                continue;
            }
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                depth -= 1;
                continue;
            }
            _ => {}
        }
        if depth != 0 || t.kind != TokenKind::Ident || (stage.index > 0 && i == stage.first + 1) {
            continue;
        }
        let word = t.text(env.text);
        if !STAGE_WORDS.contains(&word) {
            continue;
        }
        // A column that happens to be called `order` or `filter` is an
        // operand, not an operator.
        if input.column(word).is_some() {
            continue;
        }
        let before = &env.toks[i - 1];
        let operand_before = match before.kind {
            // `sort by order`, `a == 1 and filter == 2`: a keyword before
            // the word asks for an operand, so the word is one.
            TokenKind::Ident => {
                let prev = before.text(env.text).to_ascii_lowercase();
                !(WORD_OPERATORS.contains(&prev.as_str())
                    || matches!(
                        prev.as_str(),
                        "by" | "on" | "asc" | "desc" | "nulls" | "first" | "last" | "with" | "to"
                    )
                    || STAGE_WORDS.contains(&prev.as_str()))
            }
            TokenKind::Number | TokenKind::String | TokenKind::RParen | TokenKind::RBracket => true,
            _ => false,
        };
        if !operand_before {
            continue;
        }
        out.push(KqlDiagnostic {
            start: t.start,
            end: t.end,
            severity: KqlSeverity::Warning,
            code: "KQL009",
            message: format!("'{word}' here starts a new stage; add | before it."),
            evidence: format!("'{word}' is a tabular operator and only follows a pipe"),
            fix: Some(KqlQuickFix {
                title: format!("Insert | before {word}"),
                edits: vec![KqlEdit {
                    start: t.start,
                    end: t.start,
                    text: "| ".into(),
                }],
                changes_semantics: false,
            }),
        });
    }
}

fn contains_vs_has(env: &Env<'_>, stage: &StageSpan, out: &mut Vec<KqlDiagnostic>) {
    for i in stage.first + 1..stage.end {
        let t = &env.toks[i];
        if t.kind != TokenKind::Ident || !t.text(env.text).eq_ignore_ascii_case("contains") {
            continue;
        }
        if i > 0
            && env.toks[i - 1].kind == TokenKind::Op
            && env.tok_text(i - 1) == "!"
            && env.toks[i - 1].end == t.start
        {
            continue;
        }
        let Some(lit) = env.toks.get(i + 1).filter(|n| n.kind == TokenKind::String) else {
            continue;
        };
        let value = super::analysis::unquote(lit.text(env.text));
        // A whole alphanumeric term of three or more characters is what the
        // term index serves; shorter terms are not indexed.
        let term = value.len() >= 3 && value.chars().all(|c| c.is_alphanumeric());
        if !term {
            continue;
        }
        out.push(KqlDiagnostic {
            start: t.start,
            end: t.end,
            severity: KqlSeverity::Info,
            code: "KQL006",
            message: format!("'has' uses the term index and is usually much faster than 'contains' for a whole word like \"{value}\"."),
            evidence: "contains scans every value; has matches whole terms only".into(),
            fix: Some(KqlQuickFix {
                // The editor appends "(changes results)" to fixes that change
                // semantics, so the title stays a bare action.
                title: "Use has".into(),
                edits: vec![KqlEdit {
                    start: t.start,
                    end: t.end,
                    text: "has".into(),
                }],
                changes_semantics: true,
            }),
        });
    }
}

/// KQL007: `Column == "value"` where the values already sampled for that
/// table column never match `value` exactly but one matches ignoring case.
/// `==` is case-sensitive in KQL, so this is the classic reason a filter
/// returns nothing. Reads only values the editor already sampled (for value
/// completion); it never sends a request, so nothing runs while you type.
pub fn case_hints(
    text: &str,
    schema: &KqlSchema,
    values: &super::values::KqlValueCatalog,
) -> Vec<KqlDiagnostic> {
    if values.is_empty() {
        return Vec::new();
    }
    let text = &*super::kql_text(text);
    let p = parsed(text);
    let analysis = all_pipelines(text, schema);
    let env = Env::new(text, &p, schema);
    let mut out = Vec::new();
    for pipeline in &analysis.pipelines {
        for stage in pipeline.stages.iter().skip(1) {
            if !matches!(stage.operator.as_str(), "where" | "filter") {
                continue;
            }
            let input = &pipeline.scopes[stage.index];
            case_hints_in_stage(&env, stage, input, values, &mut out);
        }
    }
    out.sort_by_key(|d| (d.start, d.end));
    out
}

fn case_hints_in_stage(
    env: &Env<'_>,
    stage: &StageSpan,
    input: &Scope,
    values: &super::values::KqlValueCatalog,
    out: &mut Vec<KqlDiagnostic>,
) {
    let Some(source_expr) = input.source_expr.as_deref() else {
        return;
    };
    for i in stage.first + 1..stage.end.saturating_sub(2) {
        let (col, op, lit) = (&env.toks[i], &env.toks[i + 1], &env.toks[i + 2]);
        if col.kind != TokenKind::Ident
            || op.kind != TokenKind::Op
            || env.tok_text(i + 1) != "=="
            || lit.kind != TokenKind::String
        {
            continue;
        }
        let Some(column) = input.column(col.text(env.text)) else {
            continue;
        };
        let super::analysis::ColumnOrigin::Table { column: name, .. } = &column.origin else {
            continue;
        };
        let raw = lit.text(env.text);
        let wanted = super::analysis::unquote(raw);
        let sampled = values.sampled_for_column(source_expr, name);
        if sampled.is_empty() || sampled.iter().any(|v| v.value == wanted) {
            continue;
        }
        let Some(hit) = sampled
            .iter()
            .find(|v| v.value.to_lowercase() == wanted.to_lowercase())
        else {
            continue;
        };
        let quote = if raw.starts_with('\'') { '\'' } else { '"' };
        out.push(KqlDiagnostic {
            start: lit.start,
            end: lit.end,
            severity: KqlSeverity::Info,
            code: "KQL007",
            message: format!(
                "No sampled {name} value is exactly \"{wanted}\", but \"{}\" is. == is case-sensitive; use the exact value, or =~ to ignore case.",
                hit.value
            ),
            evidence: format!(
                "Checked against {} sampled values of {name} (sampled, not the full column)",
                sampled.len()
            ),
            fix: Some(KqlQuickFix {
                title: format!("Use \"{}\"", hit.value),
                edits: vec![KqlEdit {
                    start: lit.start,
                    end: lit.end,
                    text: super::values::kql_string_literal(&hit.value, quote),
                }],
                changes_semantics: true,
            }),
        });
    }
}

/// Aggregation calls are valid only where rows are grouped.
fn aggregates_outside_summarize(env: &Env<'_>, stage: &StageSpan, out: &mut Vec<KqlDiagnostic>) {
    let op = stage.operator.as_str();
    // In a graph pattern `any()` and `all()` ask about the edges of a path.
    if op.starts_with("graph") {
        return;
    }
    if matches!(
        op,
        "summarize"
            | "make-series"
            | "top-nested"
            | "evaluate"
            | "partition"
            | "fork"
            | "facet"
            | "mv-apply"
            | "scan"
    ) {
        return;
    }
    let vocab = vocabulary();
    // Skip nested tabular groups: `join (T | summarize …)`, `toscalar(…)`.
    let mut skip_until = 0usize;
    for i in stage.first + 1..stage.end {
        if i < skip_until {
            continue;
        }
        let t = &env.toks[i];
        if t.kind == TokenKind::LParen || t.kind == TokenKind::LBrace {
            let close = env.matching_close(i, stage.end);
            let nested = (i + 1..close).any(|k| env.toks[k].kind == TokenKind::Pipe)
                || (i > 0
                    && matches!(
                        env.tok_text(i - 1).to_ascii_lowercase().as_str(),
                        "toscalar" | "materialize" | "join" | "lookup" | "union"
                    ));
            if nested {
                skip_until = close + 1;
            }
            continue;
        }
        if t.kind != TokenKind::Ident
            || !env
                .toks
                .get(i + 1)
                .is_some_and(|n| n.kind == TokenKind::LParen)
        {
            continue;
        }
        let name = t.text(env.text);
        if name == "count" && matches!(op, "count") {
            continue;
        }
        // These two also merge the sketches of one row.
        if matches!(name, "hll_merge" | "tdigest_merge") {
            continue;
        }
        if vocab.is_aggregate(name) && vocab.function(name).is_some_and(|f| f.name == name) {
            out.push(KqlDiagnostic {
                start: t.start,
                end: t.end,
                severity: KqlSeverity::Error,
                code: "KQL003",
                message: format!("{name}() is an aggregation; use it inside summarize (or make-series), not {op}."),
                evidence: format!("{name} is an aggregation function"),
                fix: None,
            });
        }
    }
}

fn missing_time_filter(env: &Env<'_>, pipeline: &PipelineScopes, out: &mut Vec<KqlDiagnostic>) {
    let source = &pipeline.stages[0];
    if source.first >= source.end {
        return;
    }
    let Some(table) = env.schema.table(env.tok_text(source.first)) else {
        return;
    };
    let Some(time) = table.time_column() else {
        return;
    };
    let Some(rows) = table.row_count.filter(|r| *r >= LARGE_TABLE_ROWS) else {
        return;
    };
    for stage in pipeline.stages.iter().skip(1) {
        match stage.operator.as_str() {
            "where" | "filter" => {
                let scope = &pipeline.scopes[stage.index];
                let filters_time = (stage.first + 1..stage.end).any(|i| {
                    env.toks[i].kind == TokenKind::Ident
                        && scope
                            .column(env.tok_text(i))
                            .is_some_and(|c| c.ty == KqlType::DateTime)
                });
                if filters_time {
                    return;
                }
            }
            "summarize" | "join" | "lookup" | "make-series" | "distinct" | "count" | "top"
            | "sort" | "order" => {
                let t = &env.toks[source.first];
                out.push(KqlDiagnostic {
                    start: t.start,
                    end: t.end,
                    severity: KqlSeverity::Warning,
                    code: "KQL004",
                    message: format!(
                        "{} is large and is {} with no time filter; add a filter such as | where {} > ago(1d) first.",
                        table.name,
                        if matches!(stage.operator.as_str(), "join" | "lookup") { "joined" } else { "aggregated" },
                        time.name
                    ),
                    evidence: format!("about {} rows (TotalRowCount from the cluster's table details); no where on a datetime column before {}", super::values::group_digits(rows), stage.operator),
                    fix: None,
                });
                return;
            }
            _ => {}
        }
    }
}

/// Words a stage may contain that are neither columns nor functions.
fn is_known_word(env: &Env<'_>, word: &str) -> bool {
    let lower = word.to_ascii_lowercase();
    if WORD_OPERATORS.contains(&lower.as_str())
        || matches!(
            lower.as_str(),
            "by" | "on"
                | "with"
                | "kind"
                | "asc"
                | "desc"
                | "nulls"
                | "first"
                | "last"
                | "true"
                | "false"
                | "null"
                | "to"
                | "from"
                | "step"
                | "of"
                | "typeof"
                | "limit"
                | "default"
                | "regex"
                | "dynamic"
                | "datetime"
                | "timespan"
                | "time"
                | "date"
                | "guid"
                | "uuid"
                | "uniqueid"
                | "bool"
                | "boolean"
                | "double"
                | "int"
                | "long"
                | "real"
                | "string"
                | "decimal"
                | "$left"
                | "$right"
                | "withsource"
                | "isfuzzy"
                | "bagexpansion"
                | "with_itemindex"
                | "hint"
                | "others"
                | "granny-asc"
                | "granny-desc"
                | "range"
        )
    {
        return true;
    }
    let in_list = |list: &[super::vocabulary::KeywordDoc]| {
        list.iter().any(|k| k.name.eq_ignore_ascii_case(word))
    };
    in_list(JOIN_KINDS)
        || in_list(UNION_KINDS)
        || in_list(PARSE_KINDS)
        || in_list(BAG_EXPANSION_KINDS)
        || in_list(RENDER_CHARTS)
        || in_list(RENDER_KINDS)
        || in_list(RENDER_PROPERTIES)
        || in_list(PLUGINS)
        || vocabulary().operator(word).is_some()
        || env.lets.contains_key(word)
        || env.schema.table(word).is_some()
}

/// Columns shown by name in KQL002's evidence before "and N more".
const EVIDENCE_COLUMNS: usize = 8;

/// "where (stage 2) receives 22 columns: StartTime, State, … and 14 more".
fn stage_columns_evidence(stage: &StageSpan, input: &Scope) -> String {
    let count = input.columns.len();
    let names: Vec<&str> = input
        .columns
        .iter()
        .take(EVIDENCE_COLUMNS)
        .map(|c| c.name.as_str())
        .collect();
    let more = count.saturating_sub(names.len());
    let list = if more > 0 {
        format!("{} and {more} more", names.join(", "))
    } else {
        names.join(", ")
    };
    let noun = if count == 1 { "column" } else { "columns" };
    format!(
        "{} (stage {}) receives {count} {noun}: {list}",
        stage.operator,
        stage.index + 1
    )
}

const COLUMN_STAGES: &[&str] = &[
    "where",
    "filter",
    "extend",
    "project",
    "project-away",
    "project-keep",
    "summarize",
    "sort",
    "order",
    "top",
    "distinct",
    "mv-expand",
];

fn unknown_columns(
    env: &Env<'_>,
    _p: &Parsed,
    stage: &StageSpan,
    input: &Scope,
    out: &mut Vec<KqlDiagnostic>,
) {
    if !input.exact || env.schema.is_empty() || !COLUMN_STAGES.contains(&stage.operator.as_str()) {
        return;
    }
    let mut defined: Vec<String> = Vec::new();
    let mut depth = 0i32;
    let mut skip_until = 0usize;
    for i in stage.first + 1..stage.end {
        if i < skip_until {
            continue;
        }
        let t = &env.toks[i];
        match t.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => {
                let close = env.matching_close(i, stage.end);
                // `guid(74be27de-…)`, `datetime(2024-01-15T10:30:00Z)`: the
                // text inside is a literal, whatever the lexer makes of it.
                // `(a, b) = f(x)` makes the columns a and b.
                if let Some((names, next)) = tuple_names(env, i, stage.end) {
                    defined.extend(names);
                    skip_until = next;
                    continue;
                }
                let literal = t.kind == TokenKind::LParen
                    && i > 0
                    && env.toks[i - 1].kind == TokenKind::Ident
                    && matches!(
                        env.tok_text(i - 1).to_ascii_lowercase().as_str(),
                        "guid"
                            | "uuid"
                            | "uniqueid"
                            | "datetime"
                            | "date"
                            | "time"
                            | "timespan"
                            | "real"
                            | "double"
                            | "decimal"
                            | "int"
                            | "long"
                            | "bool"
                            | "boolean"
                            | "dynamic"
                            | "typeof"
                    );
                if literal || (i + 1..close).any(|k| env.toks[k].kind == TokenKind::Pipe) {
                    skip_until = close + 1;
                    continue;
                }
                depth += 1;
                continue;
            }
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                depth -= 1;
                continue;
            }
            TokenKind::Ident => {}
            _ => continue,
        }
        let word = t.text(env.text);
        let next = env.toks.get(i + 1);
        let prev = env.toks.get(i.wrapping_sub(1)).filter(|_| i > 0);
        // Function calls, member names, assignment targets, typed parse
        // names and `name:type` pairs are not column references.
        if next.is_some_and(|n| n.kind == TokenKind::LParen)
            || prev.is_some_and(|p| p.kind == TokenKind::Dot)
            || prev.is_some_and(|p| {
                p.kind == TokenKind::Op
                    && p.text(env.text) == "="
                    && i >= 2
                    && matches!(
                        env.tok_text(i - 2).to_ascii_lowercase().as_str(),
                        "kind"
                            | "with_itemindex"
                            | "withsource"
                            | "bagexpansion"
                            | "isfuzzy"
                            | "strategy"
                            | "shufflekey"
                            | "num_partitions"
                    )
            })
            || next.is_some_and(|n| {
                n.kind == TokenKind::Op && (n.text(env.text) == "=" || n.text(env.text) == ":")
            })
            || prev.is_some_and(|p| p.kind == TokenKind::Op && p.text(env.text) == ":")
        {
            if next.is_some_and(|n| n.kind == TokenKind::Op && n.text(env.text) == "=") {
                defined.push(word.to_string());
            }
            continue;
        }
        // `Damage*` is a wildcard pattern, not a column.
        let star = |tok: Option<&sqlly_lang::kql::lexer::Token>| {
            tok.is_some_and(|n| {
                n.kind == TokenKind::Op
                    && n.text(env.text) == "*"
                    && (n.start == t.end || n.end == t.start)
            })
        };
        if star(next) || star(prev) {
            continue;
        }
        // Cheapest checks first: nearly every identifier is a column.
        if input.column(word).is_some()
            || defined.iter().any(|d| d == word)
            || is_known_word(env, word)
        {
            continue;
        }
        let _ = depth;
        // The stage's columns are known exactly, so the name is a definite
        // error; suggest the closest one (case, spelling, abbreviation).
        let best =
            super::error_fix::closest_names(word, input.columns.iter().map(|c| c.name.as_str()))
                .into_iter()
                .next();
        let message = match &best {
            Some((c, super::error_fix::NameMatch::CaseOnly)) => {
                format!("Column names are case-sensitive: did you mean '{c}'?")
            }
            Some((c, _)) => format!("Unknown column '{word}'. Did you mean '{c}'?"),
            None => format!("Unknown column '{word}' at this stage."),
        };
        let close = best.map(|(c, _)| c);
        out.push(KqlDiagnostic {
            start: t.start,
            end: t.end,
            severity: KqlSeverity::Error,
            code: "KQL002",
            message,
            evidence: stage_columns_evidence(stage, input),
            fix: close.map(|c| KqlQuickFix {
                title: format!("Change to {c}"),
                edits: vec![KqlEdit {
                    start: t.start,
                    end: t.end,
                    // `Event Type` must be written `['Event Type']`.
                    text: super::complete::quote_name(&c),
                }],
                changes_semantics: false,
            }),
        });
    }
}
