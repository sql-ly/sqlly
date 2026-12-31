//! Pipeline debugger planner: for the tabular statement under the cursor,
//! decides which stage prefixes may be run, with what warnings, and builds
//! the bounded preview / count / schema request for one stage. Requests are
//! the raw source up to the stage plus one appended operator; nothing is ever
//! inserted upstream, so earlier operators keep their meaning.

use super::lexer::{Token, TokenKind};
use super::pipeline::{StageKind, script_tokens_at};
use super::tokens::{Depth, significant_between as significant};

/// Rows fetched by a stage preview.
pub const DEFAULT_PREVIEW_ROWS: u32 = 200;
/// Requested server timeout for a stage request.
pub const DEFAULT_SERVER_TIMEOUT_SECS: u32 = 30;
/// Stages run automatically by "run all" before asking to continue.
pub const DEFAULT_MAX_AUTO_STAGES: usize = 5;
/// Concurrent requests per debug session.
pub const DEFAULT_MAX_CONCURRENT_REQUESTS: usize = 1;

/// Why no stage of the script can be debugged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanRefusal {
    /// The script holds a management (`.`) command.
    ManagementCommand,
    /// There is no tabular statement to inspect.
    NoTabularStatement,
}

/// Why a stage (and every stage after it) must not run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefusalReason {
    /// `fork` / `facet` produce several result tables.
    MultipleOutputs,
    /// `evaluate` of a plugin with side effects or external calls (lower-cased name).
    SideEffectPlugin(String),
    /// A stage after `render`, which must be last.
    AfterRender,
}

/// Why a stage needs the user's explicit approval before it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalReason {
    ExternalData,
    ExternalTable,
    CrossCluster,
    /// `evaluate` of a plugin the planner does not classify (lower-cased name).
    UnknownPlugin(String),
}

/// What makes a stage's output nondeterministic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NondeterminismSource {
    Sample,
    /// `take` / `limit` with no `sort` / `order` / `top` before it.
    UnorderedTake,
    RandomFunction,
    /// `take_any()` / `any()` style aggregates.
    ArbitraryAggregate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageWarning {
    /// Output can differ between runs; exact comparisons are disabled. Set on
    /// the stage that introduces it and every stage after.
    Nondeterministic(NondeterminismSource),
    /// `consume` returns no rows.
    NoOutput,
    /// `render` is presentation only; its preview is the previous stage's output.
    Presentation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Eligibility {
    Ok,
    Warn(Vec<StageWarning>),
    NeedsApproval(ApprovalReason),
    Refused(RefusalReason),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagePlan {
    pub index: usize,
    /// Byte range of the stage text in the script.
    pub start: usize,
    pub end: usize,
    pub operator: String,
    pub kind: StageKind,
    pub eligibility: Eligibility,
    /// Every distinct reason this stage's request needs approval for (the
    /// prelude and all stages up to it), in the order they appear.
    /// `eligibility` names only the first; an approval covers a request only
    /// when it covers all of these.
    pub approvals: Vec<ApprovalReason>,
    /// Warnings that also hold when `eligibility` is `NeedsApproval`.
    pub warnings: Vec<StageWarning>,
    /// The stage whose output a request for this stage returns: itself, or
    /// the stage before a `render`.
    pub output_stage: usize,
    /// An empty input is sure to give an empty output (filters,
    /// projections, sorts, grouped aggregations). False for anything that
    /// can return rows from nothing: the source, `union`, `summarize`
    /// without `by`, `count`, right or full outer joins, plugins.
    pub keeps_empty: bool,
}

impl StagePlan {
    /// False once anything up to this stage is nondeterministic.
    pub fn exact_comparisons(&self) -> bool {
        !self
            .warnings
            .iter()
            .any(|w| matches!(w, StageWarning::Nondeterministic(_)))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DebugPlan {
    pub refusal: Option<PlanRefusal>,
    /// Index of the target statement in its query.
    pub statement_index: Option<usize>,
    /// Byte range of the target statement.
    pub statement_start: usize,
    pub statement_end: usize,
    /// Prelude statements before the target, verbatim, joined with `;\n`
    /// (no trailing `;`). Empty when there are none.
    pub prelude: String,
    pub stages: Vec<StagePlan>,
    /// The prelude or statement calls `now()` / `ago()`; pin `query_now`.
    pub uses_relative_time: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestMode {
    Preview { rows: u32 },
    Count,
    Schema,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RequestOptions {
    /// ISO-8601 UTC anchor for `now()` / `ago()`, e.g. `2026-01-02T03:04:05Z`.
    pub query_now: Option<String>,
    pub server_timeout_secs: Option<u32>,
    /// The user approved external / cross-cluster access for this request.
    pub approved: bool,
}

impl RequestOptions {
    pub fn with_defaults() -> Self {
        RequestOptions {
            query_now: None,
            server_timeout_secs: Some(DEFAULT_SERVER_TIMEOUT_SECS),
            approved: false,
        }
    }
}

/// Why `build_stage_request` produced no request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    Plan(PlanRefusal),
    StageOutOfRange,
    Stage(RefusalReason),
    NeedsApproval(ApprovalReason),
    /// `query_now` is not a plain ISO-8601 timestamp.
    InvalidQueryNow,
}

/// How a row count was obtained.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provenance {
    /// From `| count` on the full prefix.
    Exact,
    /// Rows in a bounded preview: the true count is at least this.
    PreviewLowerBound,
    /// From table metadata, not from running the prefix.
    Metadata,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CountObservation {
    pub rows: u64,
    pub provenance: Provenance,
}

/// `cur / prev` when both counts are exact and `prev` is non-zero; any other
/// provenance would make the ratio misleading.
pub fn count_change(prev: Option<CountObservation>, cur: Option<CountObservation>) -> Option<f64> {
    let (prev, cur) = (prev?, cur?);
    if prev.provenance != Provenance::Exact || cur.provenance != Provenance::Exact || prev.rows == 0
    {
        return None;
    }
    Some(cur.rows as f64 / prev.rows as f64)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ColumnChange {
    Added {
        name: String,
        ty: String,
    },
    Removed {
        name: String,
        ty: String,
    },
    TypeChanged {
        name: String,
        from: String,
        to: String,
    },
    Unchanged {
        name: String,
        ty: String,
    },
}

/// Column-by-column difference between two stage schemas (`(name, type)`).
/// Follows `cur`'s order; a removed column is placed after the nearest
/// earlier column of `prev` that survives.
pub fn diff_schema(prev: &[(String, String)], cur: &[(String, String)]) -> Vec<ColumnChange> {
    fn find<'a>(cols: &'a [(String, String)], name: &str) -> Option<&'a String> {
        cols.iter().find(|(n, _)| n == name).map(|(_, t)| t)
    }
    let mut out: Vec<ColumnChange> = cur
        .iter()
        .map(|(name, ty)| match find(prev, name) {
            None => ColumnChange::Added {
                name: name.clone(),
                ty: ty.clone(),
            },
            Some(old) if old != ty => ColumnChange::TypeChanged {
                name: name.clone(),
                from: old.clone(),
                to: ty.clone(),
            },
            Some(_) => ColumnChange::Unchanged {
                name: name.clone(),
                ty: ty.clone(),
            },
        })
        .collect();
    let name_of = |c: &ColumnChange| match c {
        ColumnChange::Added { name, .. }
        | ColumnChange::Removed { name, .. }
        | ColumnChange::TypeChanged { name, .. }
        | ColumnChange::Unchanged { name, .. } => name.clone(),
    };
    let mut anchor: Option<String> = None;
    let mut last_inserted: Option<usize> = None;
    for (name, ty) in prev {
        if find(cur, name).is_some() {
            anchor = Some(name.clone());
            last_inserted = None;
            continue;
        }
        let pos = match (last_inserted, &anchor) {
            (Some(p), _) => p + 1,
            (None, Some(a)) => out
                .iter()
                .position(|c| name_of(c) == *a && !matches!(c, ColumnChange::Removed { .. }))
                .map_or(0, |p| p + 1),
            (None, None) => 0,
        };
        out.insert(
            pos,
            ColumnChange::Removed {
                name: name.clone(),
                ty: ty.clone(),
            },
        );
        last_inserted = Some(pos);
    }
    out
}

const SIDE_EFFECT_PLUGINS: &[&str] = &[
    "python",
    "r",
    "sql_request",
    "cosmosdb_sql_request",
    "http_request",
    "http_request_post",
    "mysql_request",
    "postgresql_request",
    "azure_digital_twins_query_request",
    "dax_request",
    "gql_request",
    "infer_storage_schema",
    "infer_storage_schema_with_suggestions",
];

pub(super) const KNOWN_SAFE_PLUGINS: &[&str] = &[
    "bag_unpack",
    "pivot",
    "narrow",
    "autocluster",
    "basket",
    "diffpatterns",
    "diffpatterns_text",
    "preview",
    "schema_merge",
    "rolling_percentile",
    "dcount_intersect",
    "session_count",
    "sliding_window_counts",
    "funnel_sequence",
    "funnel_sequence_completion",
    "active_users_count",
    "activity_counts_metrics",
    "activity_engagement",
    "activity_metrics",
    "new_activity_metrics",
    "ipv4_lookup",
    "ipv6_lookup",
    "market_basket",
    "identity_basket",
    "percentiles_linear_fit",
    "time_weighted_avg",
    "time_weighted_val",
    "geo_line_lookup",
    "geo_polygon_lookup",
    "series_fit_poly",
    "sequence_detect",
    "rows_near",
];

#[derive(Default)]
struct Findings {
    refused: Option<RefusalReason>,
    /// Distinct approval reasons, in order of appearance.
    approval: Vec<ApprovalReason>,
    nondeterminism: Option<NondeterminismSource>,
    relative_time: bool,
}

impl Findings {
    fn needs(&mut self, reason: ApprovalReason) {
        push_distinct(&mut self.approval, reason);
    }
}

fn push_distinct(reasons: &mut Vec<ApprovalReason>, reason: ApprovalReason) {
    if !reasons.contains(&reason) {
        reasons.push(reason);
    }
}

/// Whether a stage with top-level operator `op` (tokens `sig`, starting at
/// the operator) always returns no rows when its input has none.
fn keeps_empty(src: &str, sig: &[&Token], op: &str) -> bool {
    // Words at bracket depth 0, lowercased: `by` inside a function call or
    // a subquery's `kind=` must not count.
    let top_level = || {
        let mut depth = Depth::default();
        sig.iter().filter_map(move |t| {
            let bracket = depth.step(t.kind);
            (!bracket && depth.is_top() && t.kind == TokenKind::Ident)
                .then(|| t.text(src).to_ascii_lowercase())
        })
    };
    match op {
        "where" | "filter" | "project" | "project-away" | "project-keep" | "project-rename"
        | "project-reorder" | "extend" | "take" | "limit" | "sort" | "order" | "top"
        | "top-nested" | "top-hitters" | "distinct" | "sample" | "sample-distinct"
        | "mv-expand" | "mv-apply" | "parse" | "parse-where" | "parse-kv" | "serialize" | "as"
        | "render" | "consume" | "lookup" => true,
        // Without `by`, an aggregation returns one row even from nothing.
        "summarize" => top_level().any(|w| w == "by"),
        // The right side's rows survive an empty left in these kinds.
        "join" => {
            let words: Vec<String> = top_level().collect();
            !words.windows(2).any(|w| {
                w[0] == "kind" && matches!(w[1].as_str(), "rightouter" | "fullouter" | "rightanti")
            })
        }
        _ => false,
    }
}

fn is_call(sig: &[&Token], i: usize) -> bool {
    sig.get(i + 1).is_some_and(|t| t.kind == TokenKind::LParen)
}

/// Scan significant tokens for risks. `stage_operator` is the stage's
/// top-level operator when `sig` is one stage (else empty).
fn scan(src: &str, sig: &[&Token], stage_operator: &str, sorted_before: bool) -> Findings {
    let mut f = Findings::default();
    match stage_operator {
        "fork" | "facet" => f.refused = Some(RefusalReason::MultipleOutputs),
        "sample" | "sample-distinct" => f.nondeterminism = Some(NondeterminismSource::Sample),
        "take" | "limit" if !sorted_before => {
            f.nondeterminism = Some(NondeterminismSource::UnorderedTake)
        }
        _ => {}
    }
    for (i, tok) in sig.iter().enumerate() {
        if tok.kind != TokenKind::Ident {
            continue;
        }
        let word = tok.text(src).to_ascii_lowercase();
        // Property access (`x.now`) is not a function call.
        let after_dot = i > 0 && sig[i - 1].kind == TokenKind::Dot;
        match word.as_str() {
            "now" | "ago" if is_call(sig, i) && !after_dot => f.relative_time = true,
            "rand" | "new_guid" if is_call(sig, i) && !after_dot => {
                f.nondeterminism
                    .get_or_insert(NondeterminismSource::RandomFunction);
            }
            "take_any" | "take_anyif" | "any" | "anyif" if is_call(sig, i) && !after_dot => {
                f.nondeterminism
                    .get_or_insert(NondeterminismSource::ArbitraryAggregate);
            }
            "externaldata" if !after_dot => {
                f.needs(ApprovalReason::ExternalData);
            }
            "external_table" if is_call(sig, i) && !after_dot => {
                f.needs(ApprovalReason::ExternalTable);
            }
            "cluster" if is_call(sig, i) && !after_dot => {
                f.needs(ApprovalReason::CrossCluster);
            }
            "fork" | "facet" if i > 0 && sig[i - 1].kind == TokenKind::Pipe => {
                f.refused.get_or_insert(RefusalReason::MultipleOutputs);
            }
            "evaluate" if !after_dot => {
                // `evaluate [hint.x = y …] plugin(…)`: the plugin is the first call.
                let plugin = (i + 1..sig.len())
                    .find(|&j| sig[j].kind == TokenKind::Ident && is_call(sig, j))
                    .map(|j| sig[j].text(src).to_ascii_lowercase());
                if let Some(p) = plugin {
                    if SIDE_EFFECT_PLUGINS.contains(&p.as_str()) || p.starts_with("ai_") {
                        f.refused.get_or_insert(RefusalReason::SideEffectPlugin(p));
                    } else if !KNOWN_SAFE_PLUGINS.contains(&p.as_str()) {
                        f.needs(ApprovalReason::UnknownPlugin(p));
                    }
                }
            }
            _ => {}
        }
    }
    f
}

/// Plan the debugger for the tabular statement at `cursor` in `src`. Only the
/// query around the caret counts: another one in the tab runs on its own.
pub fn plan_debug(src: &str, cursor: usize) -> DebugPlan {
    let (script, tokens) = script_tokens_at(src, cursor);
    let mut plan = DebugPlan {
        refusal: None,
        statement_index: None,
        statement_start: 0,
        statement_end: 0,
        prelude: String::new(),
        stages: Vec::new(),
        uses_relative_time: false,
    };
    if script.has_command() {
        plan.refusal = Some(PlanRefusal::ManagementCommand);
        return plan;
    }
    // A T-SQL query has no stages to step through.
    let Some((idx, stmt)) = script
        .tabular_at(cursor)
        .filter(|(_, s)| !s.stages.is_empty())
    else {
        plan.refusal = Some(PlanRefusal::NoTabularStatement);
        return plan;
    };
    plan.statement_index = Some(idx);
    plan.statement_start = stmt.start;
    plan.statement_end = stmt.end;

    let prelude: Vec<_> = script.statements[..idx]
        .iter()
        .filter(|s| s.kind.is_prelude())
        .collect();
    plan.prelude = prelude
        .iter()
        .map(|s| s.text(src))
        .collect::<Vec<_>>()
        .join(";\n");
    let mut refused: Option<RefusalReason> = None;
    let mut approvals: Vec<ApprovalReason> = Vec::new();
    for s in &prelude {
        let f = scan(src, &significant(&tokens, s.start, s.end), "", true);
        plan.uses_relative_time |= f.relative_time;
        refused = refused.or(f.refused);
        for reason in f.approval {
            push_distinct(&mut approvals, reason);
        }
    }

    let mut sorted = false;
    let mut nondeterminism: Option<NondeterminismSource> = None;
    let mut seen_render = false;
    for (i, stage) in stmt.stages.iter().enumerate() {
        let op = if i == 0 { "" } else { stage.operator.as_str() };
        let sig = significant(&tokens, stage.start, stage.end);
        let f = scan(src, &sig, op, sorted);
        plan.uses_relative_time |= f.relative_time;
        if seen_render && refused.is_none() {
            refused = Some(RefusalReason::AfterRender);
        }
        refused = refused.or(f.refused);
        for reason in f.approval {
            push_distinct(&mut approvals, reason);
        }
        if matches!(op, "sort" | "order" | "top") {
            sorted = true;
        }
        if nondeterminism.is_none() {
            nondeterminism = f.nondeterminism;
        }
        let is_render = op == "render";
        let mut warnings = Vec::new();
        if let Some(n) = nondeterminism {
            warnings.push(StageWarning::Nondeterministic(n));
        }
        if op == "consume" {
            warnings.push(StageWarning::NoOutput);
        }
        if is_render {
            warnings.push(StageWarning::Presentation);
        }
        let eligibility = if let Some(r) = &refused {
            Eligibility::Refused(r.clone())
        } else if let Some(a) = approvals.first() {
            Eligibility::NeedsApproval(a.clone())
        } else if warnings.is_empty() {
            Eligibility::Ok
        } else {
            Eligibility::Warn(warnings.clone())
        };
        plan.stages.push(StagePlan {
            index: i,
            start: stage.start,
            end: stage.end,
            operator: stage.operator.clone(),
            kind: stage.kind,
            eligibility,
            approvals: approvals.clone(),
            warnings,
            output_stage: if is_render { i.saturating_sub(1) } else { i },
            keeps_empty: i > 0 && keeps_empty(src, &sig, op),
        });
        seen_render |= is_render;
    }
    plan
}

fn valid_query_now(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 40
        && s.starts_with(|c: char| c.is_ascii_digit())
        && s.chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '-' | ':' | '.' | 'T' | 'Z' | '+'))
}

/// The request text for one stage: option `set` lines, the prelude, the raw
/// statement source up to the stage's output stage, then the mode operator on
/// its own line (so a trailing `//` comment cannot swallow it).
pub fn build_stage_request(
    plan: &DebugPlan,
    src: &str,
    stage_index: usize,
    mode: RequestMode,
    opts: &RequestOptions,
) -> Result<String, Refusal> {
    if let Some(r) = plan.refusal {
        return Err(Refusal::Plan(r));
    }
    let stage = plan
        .stages
        .get(stage_index)
        .ok_or(Refusal::StageOutOfRange)?;
    match &stage.eligibility {
        Eligibility::Refused(r) => return Err(Refusal::Stage(r.clone())),
        Eligibility::NeedsApproval(a) if !opts.approved => {
            return Err(Refusal::NeedsApproval(a.clone()));
        }
        _ => {}
    }
    let output = plan
        .stages
        .get(stage.output_stage)
        .ok_or(Refusal::StageOutOfRange)?;
    let body = src
        .get(plan.statement_start..output.end)
        .ok_or(Refusal::StageOutOfRange)?;
    let tail = match mode {
        RequestMode::Preview { rows } => format!("take {rows}"),
        RequestMode::Count => "count".to_string(),
        RequestMode::Schema => "getschema".to_string(),
    };
    assemble_request(plan, body, &[tail], opts)
}

/// A request whose body is arbitrary tabular text (a stage prefix, a join's
/// right side, a rewritten prefix) followed by `tail` operators, each on its
/// own `| ` line. The body is governed by the eligibility of
/// `governing_stage`: the caller must pick the stage whose scan covers every
/// table and plugin the body reads, so refusals and approvals hold exactly as
/// for [`build_stage_request`]. Nothing is inserted into the body.
pub fn build_custom_request(
    plan: &DebugPlan,
    governing_stage: usize,
    body: &str,
    tail: &[String],
    opts: &RequestOptions,
) -> Result<String, Refusal> {
    if let Some(r) = plan.refusal {
        return Err(Refusal::Plan(r));
    }
    let stage = plan
        .stages
        .get(governing_stage)
        .ok_or(Refusal::StageOutOfRange)?;
    match &stage.eligibility {
        Eligibility::Refused(r) => return Err(Refusal::Stage(r.clone())),
        Eligibility::NeedsApproval(a) if !opts.approved => {
            return Err(Refusal::NeedsApproval(a.clone()));
        }
        _ => {}
    }
    assemble_request(plan, body, tail, opts)
}

fn assemble_request(
    plan: &DebugPlan,
    body: &str,
    tail: &[String],
    opts: &RequestOptions,
) -> Result<String, Refusal> {
    let mut out = String::with_capacity(body.len() + plan.prelude.len() + 96);
    if let Some(now) = &opts.query_now {
        if !valid_query_now(now) {
            return Err(Refusal::InvalidQueryNow);
        }
        out.push_str("set query_now = datetime(");
        out.push_str(now);
        out.push_str(");\n");
    }
    if let Some(secs) = opts.server_timeout_secs {
        out.push_str(&format!("set servertimeout = {secs}s;\n"));
    }
    if !plan.prelude.is_empty() {
        out.push_str(&plan.prelude);
        out.push_str(";\n");
    }
    out.push_str(body);
    for op in tail {
        out.push_str("\n| ");
        out.push_str(op);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPEC: &str = "Events\n| where Timestamp > ago(7d)\n| where Severity == \"Error\"\n| summarize count() by Service\n| top 10 by count_";

    fn preview(plan: &DebugPlan, src: &str, i: usize) -> Result<String, Refusal> {
        build_stage_request(
            plan,
            src,
            i,
            RequestMode::Preview {
                rows: DEFAULT_PREVIEW_ROWS,
            },
            &RequestOptions::default(),
        )
    }

    #[test]
    fn stages_that_keep_an_empty_input_empty() {
        let src = "T\n| where x > 1\n| summarize count() by y\n| summarize count()\n| extend z = 1\n| union U\n| join kind=rightouter (V | summarize by k) on k\n| join (W | summarize by k) on k\n| count\n| summarize n = count() by bin(t, 1h)\n| summarize max(by_value)";
        let plan = plan_debug(src, 0);
        let keeps: Vec<bool> = plan.stages.iter().map(|s| s.keeps_empty).collect();
        assert_eq!(
            keeps,
            [
                false, true, true, false, true, false, false, true, false, true, false
            ]
        );
    }

    #[test]
    fn a_plan_covers_only_the_query_under_the_caret() {
        let src = "let n = 1;\nT | take 1\n\nlet m = 2;\nU | where a > m | take 5\n\n.drop table T\n\n--\nselect a from T";
        let plan = plan_debug(src, 0);
        assert_eq!(plan.stages.len(), 2);
        assert_eq!(
            build_stage_request(
                &plan,
                src,
                1,
                RequestMode::Count,
                &RequestOptions::default()
            )
            .unwrap(),
            "let n = 1;\nT | take 1\n| count"
        );
        let plan = plan_debug(src, src.find("where").unwrap());
        assert_eq!(plan.prelude, "let m = 2");
        assert_eq!(plan.stages.len(), 3);
        assert_eq!(
            plan_debug(src, src.find(".drop").unwrap()).refusal,
            Some(PlanRefusal::ManagementCommand)
        );
        assert_eq!(
            plan_debug(src, src.len()).refusal,
            Some(PlanRefusal::NoTabularStatement)
        );
    }

    #[test]
    fn spec_example_five_stages() {
        let plan = plan_debug(SPEC, 0);
        assert_eq!(plan.refusal, None);
        assert_eq!(plan.stages.len(), 5);
        assert!(plan.stages.iter().all(|s| s.eligibility == Eligibility::Ok));
        assert!(plan.uses_relative_time);
        assert_eq!(preview(&plan, SPEC, 0).unwrap(), "Events\n| take 200");
        assert_eq!(
            build_stage_request(
                &plan,
                SPEC,
                2,
                RequestMode::Count,
                &RequestOptions::default()
            )
            .unwrap(),
            "Events\n| where Timestamp > ago(7d)\n| where Severity == \"Error\"\n| count"
        );
        let opts = RequestOptions {
            query_now: Some("2026-01-02T03:04:05Z".into()),
            ..RequestOptions::with_defaults()
        };
        assert_eq!(
            build_stage_request(&plan, SPEC, 4, RequestMode::Schema, &opts).unwrap(),
            format!(
                "set query_now = datetime(2026-01-02T03:04:05Z);\nset servertimeout = 30s;\n{SPEC}\n| getschema"
            )
        );
        let bad = RequestOptions {
            query_now: Some("now); .drop table T".into()),
            ..Default::default()
        };
        assert_eq!(
            build_stage_request(&plan, SPEC, 1, RequestMode::Count, &bad),
            Err(Refusal::InvalidQueryNow)
        );
        assert_eq!(preview(&plan, SPEC, 9), Err(Refusal::StageOutOfRange));
    }

    #[test]
    fn quoted_pipes_and_trailing_comments() {
        let src = "T // src | not a pipe\n| where s == 'a|b' // keep | this\n| project s";
        let plan = plan_debug(src, 0);
        assert_eq!(plan.stages.len(), 3);
        assert_eq!(
            preview(&plan, src, 1).unwrap(),
            "T // src | not a pipe\n| where s == 'a|b'\n| take 200"
        );
        let src = "T | take 5 // tail";
        let plan = plan_debug(src, 0);
        let req = build_stage_request(
            &plan,
            src,
            1,
            RequestMode::Count,
            &RequestOptions::default(),
        )
        .unwrap();
        assert_eq!(req, "T | take 5\n| count");
    }

    #[test]
    fn prelude_lets_and_sets_replay_but_not_other_queries() {
        let src = "set notruncation;\nlet a = 5;\nOther | take 1;\nlet f = (n:int) { T | where x > n };\nf(a) | where y == 1;\nLast | count";
        let cursor = src.find("f(a)").unwrap();
        let plan = plan_debug(src, cursor);
        assert_eq!(plan.statement_index, Some(4));
        assert_eq!(
            plan.prelude,
            "set notruncation;\nlet a = 5;\nlet f = (n:int) { T | where x > n }"
        );
        assert_eq!(
            plan.stages.len(),
            2,
            "the nested pipe in the let body is not a stage"
        );
        assert_eq!(
            preview(&plan, src, 1).unwrap(),
            "set notruncation;\nlet a = 5;\nlet f = (n:int) { T | where x > n };\nf(a) | where y == 1\n| take 200"
        );
        assert!(!plan.uses_relative_time);
    }

    #[test]
    fn joins_with_nested_pipes() {
        let src = "A | join kind=inner (B | where k == 'x' | take 3) on k | project k";
        let plan = plan_debug(src, 0);
        assert_eq!(plan.stages.len(), 3);
        assert_eq!(plan.stages[1].kind, StageKind::Join);
        // The nested `take` is inside the join stage, not a top-level stage.
        assert_eq!(plan.stages[1].eligibility, Eligibility::Ok);
    }

    #[test]
    fn render_previews_previous_stage() {
        let src = "T | summarize c = count() by bin(ts, 1h) | render timechart";
        let plan = plan_debug(src, 0);
        assert_eq!(plan.stages[2].output_stage, 1);
        assert_eq!(
            plan.stages[2].eligibility,
            Eligibility::Warn(vec![StageWarning::Presentation])
        );
        let req = preview(&plan, src, 2).unwrap();
        assert_eq!(req, "T | summarize c = count() by bin(ts, 1h)\n| take 200");
        assert!(!req.contains("render"));
        let src = "T | render table | take 1";
        let plan = plan_debug(src, 0);
        assert_eq!(
            plan.stages[2].eligibility,
            Eligibility::Refused(RefusalReason::AfterRender)
        );
    }

    #[test]
    fn fork_and_facet_refuse_at_and_after() {
        let src = "T | where a > 1 | fork (take 1) (count) | project x";
        let plan = plan_debug(src, 0);
        assert_eq!(plan.stages[1].eligibility, Eligibility::Ok);
        assert_eq!(
            plan.stages[2].eligibility,
            Eligibility::Refused(RefusalReason::MultipleOutputs)
        );
        assert_eq!(
            plan.stages[3].eligibility,
            Eligibility::Refused(RefusalReason::MultipleOutputs)
        );
        assert_eq!(
            preview(&plan, src, 3),
            Err(Refusal::Stage(RefusalReason::MultipleOutputs))
        );
        let plan = plan_debug("T | facet by a", 0);
        assert_eq!(
            plan.stages[1].eligibility,
            Eligibility::Refused(RefusalReason::MultipleOutputs)
        );
    }

    #[test]
    fn management_and_empty_scripts_refuse_whole_plan() {
        let plan = plan_debug("T | take 1;\n.drop table T", 0);
        assert_eq!(plan.refusal, Some(PlanRefusal::ManagementCommand));
        assert!(plan.stages.is_empty());
        assert_eq!(
            preview(&plan, "", 0),
            Err(Refusal::Plan(PlanRefusal::ManagementCommand))
        );
        assert_eq!(
            plan_debug("let x = 1;", 0).refusal,
            Some(PlanRefusal::NoTabularStatement)
        );
        assert_eq!(
            plan_debug("// nothing", 0).refusal,
            Some(PlanRefusal::NoTabularStatement)
        );
    }

    #[test]
    fn plugins_are_classified() {
        let plan = plan_debug("T | where a | evaluate python(typeof(*), 'x') | take 1", 0);
        let py = Eligibility::Refused(RefusalReason::SideEffectPlugin("python".into()));
        assert_eq!(plan.stages[2].eligibility, py);
        assert_eq!(plan.stages[3].eligibility, py);
        let plan = plan_debug(
            "T | evaluate hint.distribution = per_node ai_embed_text('x')",
            0,
        );
        assert!(
            matches!(plan.stages[1].eligibility, Eligibility::Refused(RefusalReason::SideEffectPlugin(ref p)) if p == "ai_embed_text")
        );
        let plan = plan_debug("T | evaluate bag_unpack(d)", 0);
        assert_eq!(plan.stages[1].eligibility, Eligibility::Ok);
        let plan = plan_debug("T | evaluate mystery_plugin(d)", 0);
        assert_eq!(
            plan.stages[1].eligibility,
            Eligibility::NeedsApproval(ApprovalReason::UnknownPlugin("mystery_plugin".into()))
        );
        // A plugin nested in a join branch still counts.
        let plan = plan_debug("T | join (evaluate sql_request('cs', 'select 1')) on k", 0);
        assert!(matches!(
            plan.stages[1].eligibility,
            Eligibility::Refused(_)
        ));
        // A side-effecting plugin in a prelude let refuses everything.
        let plan = plan_debug("let x = evaluate http_request('u');\nT | take 1", 30);
        assert!(
            plan.stages
                .iter()
                .all(|s| matches!(s.eligibility, Eligibility::Refused(_)))
        );
    }

    #[test]
    fn external_and_cross_cluster_need_approval() {
        let src = "cluster('other').database('db').T | where x == 1";
        let plan = plan_debug(src, 0);
        assert_eq!(
            plan.stages[0].eligibility,
            Eligibility::NeedsApproval(ApprovalReason::CrossCluster)
        );
        assert_eq!(
            plan.stages[1].eligibility,
            Eligibility::NeedsApproval(ApprovalReason::CrossCluster)
        );
        assert_eq!(
            preview(&plan, src, 1),
            Err(Refusal::NeedsApproval(ApprovalReason::CrossCluster))
        );
        let ok = RequestOptions {
            approved: true,
            ..Default::default()
        };
        assert!(build_stage_request(&plan, src, 1, RequestMode::Count, &ok).is_ok());
        let plan = plan_debug("T | join (external_table('x')) on k", 0);
        assert_eq!(plan.stages[0].eligibility, Eligibility::Ok);
        assert_eq!(
            plan.stages[1].eligibility,
            Eligibility::NeedsApproval(ApprovalReason::ExternalTable)
        );
        let plan = plan_debug(
            "let e = externaldata(a:string) [h@'https://x'];\ne | take 1",
            60,
        );
        assert_eq!(
            plan.stages[0].eligibility,
            Eligibility::NeedsApproval(ApprovalReason::ExternalData)
        );
        // A column literally named `cluster` is not a call.
        assert_eq!(
            plan_debug("T | where cluster == 1", 0).stages[1].eligibility,
            Eligibility::Ok
        );
    }

    #[test]
    fn nondeterminism_and_consume() {
        let plan = plan_debug("T | take 10 | where a > 1", 0);
        let w = Eligibility::Warn(vec![StageWarning::Nondeterministic(
            NondeterminismSource::UnorderedTake,
        )]);
        assert_eq!(plan.stages[0].eligibility, Eligibility::Ok);
        assert_eq!(plan.stages[1].eligibility, w);
        assert_eq!(plan.stages[2].eligibility, w);
        assert!(!plan.stages[2].exact_comparisons());
        let plan = plan_debug("T | sort by a desc | take 10", 0);
        assert_eq!(plan.stages[2].eligibility, Eligibility::Ok);
        let plan = plan_debug("T | sample 5", 0);
        assert!(matches!(plan.stages[1].eligibility, Eligibility::Warn(_)));
        let plan = plan_debug("T | extend r = rand()", 0);
        assert_eq!(
            plan.stages[1].eligibility,
            Eligibility::Warn(vec![StageWarning::Nondeterministic(
                NondeterminismSource::RandomFunction
            )])
        );
        let plan = plan_debug("T | summarize take_any(x) by k", 0);
        assert!(!plan.stages[1].exact_comparisons());
        let plan = plan_debug("T | consume", 0);
        assert_eq!(
            plan.stages[1].eligibility,
            Eligibility::Warn(vec![StageWarning::NoOutput])
        );
    }

    #[test]
    fn counts_and_schema_diff() {
        let exact = |rows| {
            Some(CountObservation {
                rows,
                provenance: Provenance::Exact,
            })
        };
        let r = count_change(exact(12_400_000), exact(1_400_000)).unwrap();
        assert!((r - 0.1129).abs() < 0.001);
        assert_eq!(count_change(exact(0), exact(5)), None);
        assert_eq!(count_change(None, exact(5)), None);
        for p in [
            Provenance::PreviewLowerBound,
            Provenance::Metadata,
            Provenance::Unavailable,
        ] {
            let other = Some(CountObservation {
                rows: 10,
                provenance: p,
            });
            assert_eq!(count_change(other, exact(5)), None);
            assert_eq!(count_change(exact(5), other), None);
        }
        let cols = |v: &[(&str, &str)]| {
            v.iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect::<Vec<_>>()
        };
        let prev = cols(&[("a", "string"), ("b", "long"), ("c", "int"), ("d", "real")]);
        let cur = cols(&[("a", "string"), ("c", "long"), ("e", "bool")]);
        let d = diff_schema(&prev, &cur);
        assert_eq!(
            d,
            vec![
                ColumnChange::Unchanged {
                    name: "a".into(),
                    ty: "string".into()
                },
                ColumnChange::Removed {
                    name: "b".into(),
                    ty: "long".into()
                },
                ColumnChange::TypeChanged {
                    name: "c".into(),
                    from: "int".into(),
                    to: "long".into()
                },
                ColumnChange::Removed {
                    name: "d".into(),
                    ty: "real".into()
                },
                ColumnChange::Added {
                    name: "e".into(),
                    ty: "bool".into()
                },
            ]
        );
        let d = diff_schema(&cols(&[("x", "int"), ("y", "int")]), &cols(&[("z", "int")]));
        assert_eq!(
            d,
            vec![
                ColumnChange::Removed {
                    name: "x".into(),
                    ty: "int".into()
                },
                ColumnChange::Removed {
                    name: "y".into(),
                    ty: "int".into()
                },
                ColumnChange::Added {
                    name: "z".into(),
                    ty: "int".into()
                },
            ]
        );
        assert!(diff_schema(&[], &[]).is_empty());
    }

    #[test]
    fn long_pipelines_plan_every_stage() {
        let src = format!(
            "T{}",
            "
| where x > 1 // c | d
| extend y = x * 2"
                .repeat(75)
        );
        let plan = plan_debug(&src, src.len());
        assert_eq!(plan.stages.len(), 151);
        assert!(plan.stages.iter().all(|s| s.eligibility == Eligibility::Ok));
        let req = build_stage_request(
            &plan,
            &src,
            150,
            RequestMode::Count,
            &RequestOptions::default(),
        )
        .unwrap();
        assert!(req.ends_with(
            "extend y = x * 2
| count"
        ));
    }

    #[test]
    fn crlf_sources() {
        let src = SPEC.replace('\n', "\r\n");
        let plan = plan_debug(&src, 0);
        assert_eq!(plan.stages.len(), 5);
        let req = build_stage_request(
            &plan,
            &src,
            1,
            RequestMode::Count,
            &RequestOptions::default(),
        )
        .unwrap();
        assert_eq!(
            req.replace("\r\n", "\n"),
            "Events\n| where Timestamp > ago(7d)\n| count"
        );
    }

    #[test]
    fn every_approval_reason_of_a_request_is_listed() {
        let src = "let e = externaldata(a:long) [@'https://x/y.csv'];\nT\n| where a in (e)\n| join (cluster('c').database('d').U) on a\n| evaluate mystery(a)\n| where a in (cluster('c2').database('d').V)";
        let plan = plan_debug(src, src.len());
        assert_eq!(plan.stages[0].approvals, [ApprovalReason::ExternalData]);
        assert_eq!(
            plan.stages[2].approvals,
            [ApprovalReason::ExternalData, ApprovalReason::CrossCluster]
        );
        assert_eq!(
            plan.stages[4].approvals,
            [
                ApprovalReason::ExternalData,
                ApprovalReason::CrossCluster,
                ApprovalReason::UnknownPlugin("mystery".into())
            ],
            "a repeated reason is listed once"
        );
        assert_eq!(
            plan.stages[4].eligibility,
            Eligibility::NeedsApproval(ApprovalReason::ExternalData)
        );
        assert!(plan_debug("T | take 1", 0).stages[1].approvals.is_empty());
    }

    #[test]
    fn a_directive_line_above_a_command_refuses_the_plan() {
        let plan = plan_debug("-- sqlly grid: lock\n.drop table T", 0);
        assert_eq!(plan.refusal, Some(PlanRefusal::ManagementCommand));
        let plan = plan_debug("-- sqlly grid: lock\nT | take 1", 0);
        assert_eq!(plan.refusal, None);
        assert_eq!(plan.stages.len(), 2);
    }
}
