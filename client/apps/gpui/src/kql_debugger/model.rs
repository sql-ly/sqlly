//! Pipeline debugger view-model: the stage plan for the editor text, what
//! has run, what is queued, and what to send next. Pure (no gpui, no I/O)
//! so the state machine is unit-tested: one request at a time, a refused or
//! unapproved stage stops the queue, a failure or Stop cancels whatever is
//! left, and results survive edits only while their stage text is unchanged.

use std::collections::{BTreeMap, VecDeque};
use std::hash::{Hash as _, Hasher as _};

use sqlly_core::{CellValue, ResultColumn};
use sqlly_lang::kql::debug_plan::{
    ApprovalReason, ColumnChange, CountObservation, DEFAULT_MAX_AUTO_STAGES, DEFAULT_PREVIEW_ROWS,
    DEFAULT_SERVER_TIMEOUT_SECS, DebugPlan, Eligibility, Provenance, Refusal, RequestMode,
    RequestOptions, StagePlan, build_stage_request, count_change, diff_schema, plan_debug,
};
use sqlly_lang::kql::join_detective::{JoinProbeKind, JoinSide};
use sqlly_lang::kql::lost_row::KeySpec;

use super::join_checks::JoinSession;
use super::lost_row::{LostRowSession, PROBES_PER_RUN};
use super::what_if::{ApplyError, Slot, WhatIfError, WhatIfSession};

/// Rows fetched by one stage preview.
pub const PREVIEW_ROWS: u32 = DEFAULT_PREVIEW_ROWS;
/// Requested server timeout per stage request.
pub const SERVER_TIMEOUT_SECS: u32 = DEFAULT_SERVER_TIMEOUT_SECS;
/// Stages one Run all covers.
pub const MAX_AUTO_STAGES: usize = DEFAULT_MAX_AUTO_STAGES;
/// The client gives up this long after the server timeout should have fired.
pub const CLIENT_GRACE_SECS: u32 = 15;

/// Which request of a stage run is in flight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Preview,
    Count,
}

/// Why a stage request produced no rows.
#[derive(Clone, Debug, PartialEq)]
pub enum Failure {
    /// The server (or driver) rejected the request; its message verbatim.
    Server(String),
    /// The cluster never answered (DNS, TLS, connect or transport error):
    /// the request may not have run. The driver's text, without its
    /// "Connection error:" prefix.
    Unreachable(String),
    /// No answer within the server timeout plus a grace period.
    ClientTimeout { secs: u32 },
    /// The tab is not connected to a Kusto database.
    NotConnected,
    /// The planner refused to build the request.
    Refused(Refusal),
    /// The count request answered without a readable count.
    CountUnreadable,
    /// The request task ended without reporting an outcome.
    Lost,
}

#[derive(Clone, Debug, PartialEq)]
pub enum RunState {
    Ok,
    /// Rows arrived, then the server reported an error.
    Partial(String),
    Failed(Failure),
    /// `confirmed`: the executor reported the cancellation; otherwise the
    /// client stopped waiting.
    Canceled {
        confirmed: bool,
    },
}

impl RunState {
    pub fn has_rows(&self) -> bool {
        matches!(self, RunState::Ok | RunState::Partial(_))
    }
}

/// How one request ended. Exactly one of these is true of a request, so
/// the collector cannot report a contradictory mix.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Ending {
    /// The stream completed without an error.
    #[default]
    Completed,
    /// The server (or driver) reported an error; its message verbatim.
    Error(String),
    /// The cluster never answered; the driver's detail without its prefix.
    Unreachable(String),
    /// `confirmed`: the executor reported the cancellation; otherwise the
    /// client stopped waiting for it.
    Canceled { confirmed: bool },
    /// No answer within the server timeout plus the client grace period.
    TimedOut,
    /// The tab is not connected to a Kusto database.
    NotConnected,
    /// The request task ended without reporting anything (it panicked or
    /// was dropped): nothing is known about the request.
    Lost,
}

/// What one request returned, as collected off the UI thread.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RequestOutcome {
    pub columns: Vec<ResultColumn>,
    pub rows: Vec<Vec<CellValue>>,
    pub end: Ending,
    /// Server-reported execution time, when the server reported one.
    pub server_ms: Option<f64>,
    /// Client wall time for the request.
    pub client_ms: u128,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StageResult {
    /// The stage's own text when it ran (re-mapping key after edits).
    pub stage_text: String,
    /// Hash of prelude + statement prefix it ran (staleness key).
    pub body: u64,
    /// `query_now` it ran under.
    pub anchor: Option<String>,
    pub request: String,
    pub count_request: Option<String>,
    pub state: RunState,
    pub columns: Vec<ResultColumn>,
    pub rows: Vec<Vec<CellValue>>,
    pub preview_rows: u32,
    pub exact_count: Option<u64>,
    /// Set when the count request ended without a count.
    pub count_state: Option<RunState>,
    pub server_ms: Option<f64>,
    pub client_ms: Option<u128>,
    /// Unique per stored result; keys the rendered grid cache.
    pub seq: u64,
}

impl StageResult {
    /// The preview finished and came back under its row cap, so it holds
    /// every row the prefix produces: its row count is already exact.
    pub fn preview_complete(&self) -> bool {
        self.state == RunState::Ok && (self.rows.len() as u64) < u64::from(self.preview_rows)
    }

    /// The `| count` request ended in an error (not a user Stop) while the
    /// preview itself succeeded.
    pub fn count_failed(&self) -> bool {
        matches!(
            self.count_state,
            Some(RunState::Failed(_) | RunState::Partial(_))
        )
    }
}

/// A detective request (not a stage preview) and where its answer goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeTarget {
    /// Lost Row Detective probe of `stage`.
    LostRow { stage: usize },
    /// Join Detective probe `index` of the join at `stage`.
    Join {
        stage: usize,
        index: usize,
        kind: JoinProbeKind,
    },
    /// One request of a what-if comparison of `stage`.
    WhatIf { stage: usize, slot: Slot },
}

/// A request the view must send now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dispatch {
    pub generation: u64,
    pub stage: usize,
    pub phase: Phase,
    pub request: String,
    /// Set for detective probes; `None` for stage runs.
    pub probe: Option<ProbeTarget>,
}

#[derive(Clone, Debug, PartialEq)]
struct ProbeJob {
    target: ProbeTarget,
    request: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Queued {
    stage: usize,
    phase: Phase,
    approved: bool,
}

/// What the in-flight request is for.
#[derive(Clone, Debug, PartialEq)]
enum RunKind {
    /// A stage preview / count: the stage's own text and body key when sent.
    Stage { stage_text: String, body: u64 },
    /// A detective probe.
    Probe(ProbeTarget),
}

#[derive(Clone, Debug, PartialEq)]
struct Running {
    generation: u64,
    stage: usize,
    phase: Phase,
    kind: RunKind,
    anchor: Option<String>,
    request: String,
}

impl Running {
    fn probe(&self) -> Option<ProbeTarget> {
        match self.kind {
            RunKind::Probe(target) => Some(target),
            RunKind::Stage { .. } => None,
        }
    }
}

/// Staleness key of everything a detective session was planned against:
/// the prelude and the debugged statement, so an edit elsewhere in the
/// document does not mark the session out of date.
pub(super) fn scope_key(plan: &DebugPlan, src: &str) -> String {
    let statement = src
        .get(plan.statement_start..plan.statement_end)
        .unwrap_or("");
    format!("{}\n{}", plan.prelude, statement)
}

/// A process-wide unique number for "this content changed": sessions and
/// answers take one whenever they change, so anything the view caches from
/// them can be keyed without comparing the data.
pub(super) fn next_stamp() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

fn hash_body(prelude: &str, body: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    prelude.hash(&mut hasher);
    body.hash(&mut hasher);
    hasher.finish()
}

/// One staleness key per stage: prelude + statement up to the stage's
/// output stage (what its request runs, minus options and the appended
/// operator). Computed once per plan so reads never rebuild the text.
fn body_keys(plan: &DebugPlan, src: &str) -> Vec<u64> {
    plan.stages
        .iter()
        .map(|stage| {
            let end = plan
                .stages
                .get(stage.output_stage)
                .map_or(stage.end, |o| o.end);
            let body = src.get(plan.statement_start..end).unwrap_or("");
            hash_body(&plan.prelude, body)
        })
        .collect()
}

/// One-line note under the header about the last run sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Notice {
    /// Run all covered stages `first..=last` (zero-based) of `total`.
    RunAllCapped {
        first: usize,
        last: usize,
        total: usize,
    },
    StoppedAtApproval {
        stage: usize,
    },
    StoppedAtRefusal {
        stage: usize,
    },
    StoppedAfterFailure {
        stage: usize,
    },
    /// `stage` returned no rows, and no later stage Run all would have
    /// sent can add any, so they were not run.
    StoppedAfterEmpty {
        stage: usize,
    },
    StoppedByUser,
}

/// Why a kept result is out of date.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StaleReason {
    Edited,
    TimeAnchor,
}

/// The status glyph + word of a stage row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowStatus {
    Pending,
    Queued,
    Running,
    Ok,
    Warning,
    /// The preview is fine; only its `| count` request failed.
    CountFailed,
    Partial,
    NeedsApproval,
    Refused,
    Failed,
    Canceled,
}

impl RowStatus {
    #[cfg(test)]
    pub const ALL: [RowStatus; 11] = [
        RowStatus::Pending,
        RowStatus::Queued,
        RowStatus::Running,
        RowStatus::Ok,
        RowStatus::Warning,
        RowStatus::CountFailed,
        RowStatus::Partial,
        RowStatus::NeedsApproval,
        RowStatus::Refused,
        RowStatus::Failed,
        RowStatus::Canceled,
    ];
}

pub struct DebuggerModel {
    src: String,
    plan: DebugPlan,
    /// [`scope_key`] of the current plan.
    scope: String,
    /// [`body_keys`] of the current plan.
    body_keys: Vec<u64>,
    /// Changes on every re-plan; keys what the view derives from the plan.
    plan_stamp: u64,
    results: Vec<Option<StageResult>>,
    selected: Option<usize>,
    count_enabled: bool,
    anchor: Option<String>,
    queue: VecDeque<Queued>,
    running: Option<Running>,
    stopping: bool,
    generation: u64,
    next_seq: u64,
    notice: Option<Notice>,
    probes: VecDeque<ProbeJob>,
    lost_row: Option<LostRowSession>,
    /// Join Detective sessions, one per join stage: looking at another
    /// join never throws away answers already paid for.
    joins: BTreeMap<usize, JoinSession>,
    what_if: Option<WhatIfSession>,
}

impl DebuggerModel {
    pub fn new(src: &str, cursor: usize) -> Self {
        let plan = plan_debug(src, cursor);
        let n = plan.stages.len();
        Self {
            src: src.to_string(),
            scope: scope_key(&plan, src),
            body_keys: body_keys(&plan, src),
            plan_stamp: next_stamp(),
            plan,
            results: vec![None; n],
            selected: (n > 0).then_some(0),
            count_enabled: false,
            anchor: None,
            queue: VecDeque::new(),
            running: None,
            stopping: false,
            generation: 0,
            next_seq: 0,
            notice: None,
            probes: VecDeque::new(),
            lost_row: None,
            joins: BTreeMap::new(),
            what_if: None,
        }
    }

    pub fn src(&self) -> &str {
        &self.src
    }

    // ---- reads -------------------------------------------------------------

    pub fn plan(&self) -> &DebugPlan {
        &self.plan
    }

    pub fn plan_stamp(&self) -> u64 {
        self.plan_stamp
    }

    pub fn stages(&self) -> &[StagePlan] {
        &self.plan.stages
    }

    pub fn selected(&self) -> Option<usize> {
        self.selected
    }

    pub fn count_enabled(&self) -> bool {
        self.count_enabled
    }

    pub fn anchor(&self) -> Option<&str> {
        self.anchor.as_deref()
    }

    pub fn notice(&self) -> Option<Notice> {
        self.notice
    }

    #[cfg(test)]
    pub fn is_running(&self) -> bool {
        self.running.is_some()
    }

    pub fn is_busy(&self) -> bool {
        self.running.is_some() || !self.queue.is_empty() || !self.probes.is_empty()
    }

    /// The stage whose preview / count is in flight (not detective probes).
    pub fn running_stage(&self) -> Option<usize> {
        self.running
            .as_ref()
            .filter(|r| r.probe().is_none())
            .map(|r| r.stage)
    }

    /// The detective probe in flight, if any.
    pub fn running_probe(&self) -> Option<ProbeTarget> {
        self.running.as_ref().and_then(Running::probe)
    }

    pub fn running_generation(&self) -> Option<u64> {
        self.running.as_ref().map(|r| r.generation)
    }

    pub fn result(&self, stage: usize) -> Option<&StageResult> {
        self.results.get(stage).and_then(Option::as_ref)
    }

    /// The whole query.
    pub fn source(&self) -> &str {
        &self.src
    }

    /// The stage's own source text.
    pub fn stage_text(&self, stage: usize) -> &str {
        self.plan
            .stages
            .get(stage)
            .and_then(|s| self.src.get(s.start..s.end))
            .unwrap_or("")
    }

    /// Byte range of the stage in the editor text.
    pub fn stage_range(&self, stage: usize) -> Option<std::ops::Range<usize>> {
        self.plan.stages.get(stage).map(|s| s.start..s.end)
    }

    /// Staleness key of what the stage's request runs (see [`body_keys`]).
    fn body_key(&self, stage: usize) -> u64 {
        self.body_keys.get(stage).copied().unwrap_or(0)
    }

    /// Why the stored result no longer matches what the stage would run now:
    /// the query was edited upstream, or the time anchor moved.
    pub fn stale_reason(&self, stage: usize) -> Option<StaleReason> {
        let result = self.result(stage)?;
        if result.body != self.body_key(stage) {
            Some(StaleReason::Edited)
        } else if self.plan.uses_relative_time && result.anchor != self.anchor {
            Some(StaleReason::TimeAnchor)
        } else {
            None
        }
    }

    pub fn is_stale(&self, stage: usize) -> bool {
        self.stale_reason(stage).is_some()
    }

    pub fn row_status(&self, stage: usize) -> RowStatus {
        if self.running_stage() == Some(stage) {
            return RowStatus::Running;
        }
        if self.queue.iter().any(|q| q.stage == stage) {
            return RowStatus::Queued;
        }
        let Some(plan) = self.plan.stages.get(stage) else {
            return RowStatus::Pending;
        };
        if let Some(result) = self.result(stage) {
            return match &result.state {
                RunState::Ok if result.count_failed() => RowStatus::CountFailed,
                RunState::Ok if plan.warnings.is_empty() => RowStatus::Ok,
                RunState::Ok => RowStatus::Warning,
                RunState::Partial(_) => RowStatus::Partial,
                RunState::Failed(_) => RowStatus::Failed,
                RunState::Canceled { .. } => RowStatus::Canceled,
            };
        }
        match plan.eligibility {
            Eligibility::Refused(_) => RowStatus::Refused,
            Eligibility::NeedsApproval(_) => RowStatus::NeedsApproval,
            Eligibility::Ok | Eligibility::Warn(_) => RowStatus::Pending,
        }
    }

    /// How many rows came out of the stage, and how that number is known.
    pub fn count_observation(&self, stage: usize) -> Option<CountObservation> {
        let result = self.result(stage)?;
        let exact_count = result.exact_count.or_else(|| {
            if result.state.has_rows() {
                self.join_exact_rows(stage)
            } else {
                None
            }
        });
        Some(match (exact_count, result.state.has_rows()) {
            (Some(rows), _) => CountObservation {
                rows,
                provenance: Provenance::Exact,
            },
            // A complete preview that came back under its row cap holds
            // every row the prefix produces, so its count is exact.
            (None, true) if result.preview_complete() => CountObservation {
                rows: result.rows.len() as u64,
                provenance: Provenance::Exact,
            },
            (None, true) => CountObservation {
                rows: result.rows.len() as u64,
                provenance: Provenance::PreviewLowerBound,
            },
            (None, false) => CountObservation {
                rows: 0,
                provenance: Provenance::Unavailable,
            },
        })
    }

    /// The joined row count from this stage's Join Checks, while they still
    /// describe the current text and the stage result is current.
    fn join_exact_rows(&self, stage: usize) -> Option<u64> {
        let join = self.joins.get(&stage)?;
        if join.scope() != self.scope || self.is_stale(stage) {
            return None;
        }
        join.joined_rows()
    }

    /// `cur / prev` against the previous stage, only when both counts are
    /// exact, current and the pipeline so far is deterministic.
    pub fn change_vs_previous(&self, stage: usize) -> Option<f64> {
        if stage == 0 || self.is_stale(stage) || self.is_stale(stage - 1) {
            return None;
        }
        if !self.plan.stages.get(stage)?.exact_comparisons() {
            return None;
        }
        count_change(
            self.count_observation(stage - 1),
            self.count_observation(stage),
        )
    }

    /// Column differences against the previous stage's result, when both
    /// have one.
    pub fn schema_diff(&self, stage: usize) -> Option<Vec<ColumnChange>> {
        let cur = self.result(stage).filter(|r| r.state.has_rows())?;
        let schema = |r: &StageResult| -> Vec<(String, String)> {
            r.columns
                .iter()
                .map(|c| (c.name.clone(), c.data_type.clone()))
                .collect()
        };
        let prev = stage
            .checked_sub(1)
            .and_then(|p| self.result(p))
            .filter(|r| r.state.has_rows())?;
        Some(diff_schema(&schema(prev), &schema(cur)))
    }

    pub fn options(&self, approved: bool) -> RequestOptions {
        RequestOptions {
            query_now: self.anchor.clone().filter(|_| self.plan.uses_relative_time),
            server_timeout_secs: Some(SERVER_TIMEOUT_SECS),
            approved,
        }
    }

    /// The preview request the stage would send now (for the KQL tab before
    /// a run). An unapproved stage is shown as if approved: the text is the
    /// same, sending it is what needs consent.
    pub fn preview_request(&self, stage: usize) -> Result<String, Refusal> {
        build_stage_request(
            &self.plan,
            &self.src,
            stage,
            RequestMode::Preview { rows: PREVIEW_ROWS },
            &self.options(true),
        )
    }

    // ---- edits -------------------------------------------------------------

    /// Re-plan for new editor text or a caret in another statement. Cheap and
    /// local; never sends anything. Queued (not yet sent) stages are dropped
    /// because they were chosen against the old text.
    pub fn replan(&mut self, src: &str, cursor: usize) {
        let text_changed = src != self.src;
        let plan = plan_debug(src, cursor);
        // The caret moved into another statement: everything queued or
        // planned belongs to the statement it left.
        let statement_changed = !text_changed
            && (plan.statement_index != self.plan.statement_index
                || plan.statement_start != self.plan.statement_start);
        let old_plan = std::mem::replace(&mut self.plan, plan);
        let old_src = if text_changed {
            std::mem::replace(&mut self.src, src.to_string())
        } else {
            String::new()
        };
        let old_text = |i: usize| -> Option<&str> {
            let stage = old_plan.stages.get(i)?;
            let text = if text_changed { &old_src } else { &self.src };
            text.get(stage.start..stage.end)
        };
        let n = self.plan.stages.len();
        let mut old_results = std::mem::take(&mut self.results);
        let results = (0..n)
            .map(|i| {
                let kept = old_results.get_mut(i).and_then(Option::take)?;
                (!statement_changed && old_text(i) == Some(self.stage_text(i))).then_some(kept)
            })
            .collect();
        self.results = results;
        self.scope = scope_key(&self.plan, &self.src);
        self.body_keys = body_keys(&self.plan, &self.src);
        self.plan_stamp = next_stamp();
        if text_changed || statement_changed {
            self.queue.clear();
            self.probes.clear();
        }
        if statement_changed {
            self.lost_row = None;
            self.joins.clear();
            self.what_if = None;
            self.notice = None;
        }
        // Sessions stay (marked stale by their own text key) while their
        // stage still exists; a reshaped pipeline drops them.
        if self
            .lost_row
            .as_ref()
            .is_some_and(|l| l.presence(n.saturating_sub(1)).is_none() || l.presence(n).is_some())
        {
            self.lost_row = None;
        }
        let plan = &self.plan;
        self.joins.retain(|stage, _| {
            plan.stages
                .get(*stage)
                .is_some_and(|s| matches!(s.operator.as_str(), "join" | "lookup"))
        });
        if self.what_if.as_ref().is_some_and(|w| w.stage() >= n) {
            self.what_if = None;
        }
        self.selected = match (self.selected, n) {
            (_, 0) => None,
            (Some(s), n) => Some(s.min(n - 1)),
            (None, _) => Some(0),
        };
        if self.plan.refusal.is_some() {
            self.notice = None;
        }
    }

    pub fn select(&mut self, stage: usize) {
        if stage < self.plan.stages.len() {
            self.selected = Some(stage);
        }
    }

    pub fn select_next(&mut self) {
        let n = self.plan.stages.len();
        if n == 0 {
            return;
        }
        self.selected = Some(self.selected.map_or(0, |s| (s + 1).min(n - 1)));
    }

    pub fn select_prev(&mut self) {
        if self.plan.stages.is_empty() {
            return;
        }
        self.selected = Some(self.selected.map_or(0, |s| s.saturating_sub(1)));
    }

    pub fn set_count_enabled(&mut self, on: bool) {
        self.count_enabled = on;
    }

    /// Pin `now()` / `ago()` to `now_iso` (Refreeze, or the first run).
    /// Results under the old anchor turn stale but stay visible.
    pub fn refreeze(&mut self, now_iso: String) {
        self.anchor = Some(now_iso);
    }

    // ---- runs --------------------------------------------------------------

    fn enqueue(&mut self, stage: usize, approved: bool) {
        self.queue.push_back(Queued {
            stage,
            phase: Phase::Preview,
            approved,
        });
        if self.count_enabled {
            self.queue.push_back(Queued {
                stage,
                phase: Phase::Count,
                approved,
            });
        }
    }

    fn start(&mut self) {
        self.stopping = false;
        self.notice = None;
    }

    /// Run the selected stage. `approved` is "Allow once": it applies to this
    /// run only and is never remembered.
    pub fn run_selected(&mut self, approved: bool) {
        if self.is_busy() || self.plan.refusal.is_some() {
            return;
        }
        let Some(stage) = self.selected else {
            return;
        };
        self.start();
        self.enqueue(stage, approved);
    }

    /// Select the stage after the selected one (the first when nothing is
    /// selected) and run it.
    pub fn step(&mut self) {
        if self.is_busy() || self.plan.refusal.is_some() || self.plan.stages.is_empty() {
            return;
        }
        let n = self.plan.stages.len();
        let next = match self.selected {
            None => 0,
            Some(s) if self.result(s).is_none() => s,
            Some(s) => (s + 1).min(n - 1),
        };
        self.selected = Some(next);
        self.start();
        self.enqueue(next, false);
    }

    /// Run up to [`MAX_AUTO_STAGES`] stages in order, starting at the first
    /// stage without a current result (or the first stage when every result
    /// is current).
    pub fn run_all(&mut self) {
        if self.is_busy() || self.plan.refusal.is_some() || self.plan.stages.is_empty() {
            return;
        }
        let n = self.plan.stages.len();
        let first = (0..n)
            .find(|&i| {
                self.result(i)
                    .is_none_or(|r| !matches!(r.state, RunState::Ok) || self.is_stale(i))
            })
            .unwrap_or(0);
        let last = (first + MAX_AUTO_STAGES).min(n) - 1;
        self.start();
        for stage in first..=last {
            self.enqueue(stage, false);
        }
        if last + 1 < n || first > 0 {
            self.notice = Some(Notice::RunAllCapped {
                first,
                last,
                total: n,
            });
        }
    }

    /// Stop: drop everything queued and ask for the in-flight request to be
    /// canceled. Returns the generation to cancel, if one is in flight.
    pub fn stop(&mut self) -> Option<u64> {
        let had_work = self.is_busy();
        self.queue.clear();
        self.probes.clear();
        if had_work {
            self.notice = Some(Notice::StoppedByUser);
        }
        let generation = self.running_generation();
        self.stopping = generation.is_some();
        generation
    }

    /// Stop the run sequence at `stage`. The plan may have shrunk since the
    /// request was sent, so the selection is clamped to a stage that still
    /// exists and the notice is only kept when it names one.
    fn halt(&mut self, notice: Notice, stage: usize) {
        self.queue.clear();
        self.probes.clear();
        let n = self.plan.stages.len();
        if stage < n {
            self.notice = Some(notice);
            self.selected = Some(stage);
        } else {
            self.notice = None;
            self.selected = n.checked_sub(1);
        }
    }

    /// The in-flight stage request no longer matches any stage (its text was
    /// edited or the stage is gone), so its answer would be thrown away:
    /// forget it and return its generation for the view to cancel.
    pub fn abandon_orphaned_run(&mut self) -> Option<u64> {
        let running = self.running.as_ref()?;
        let RunKind::Stage { stage_text, .. } = &running.kind else {
            return None;
        };
        if running.stage < self.plan.stages.len() && self.stage_text(running.stage) == stage_text {
            return None;
        }
        let generation = running.generation;
        self.running = None;
        self.queue.clear();
        self.stopping = false;
        Some(generation)
    }

    /// The connection (cluster or database) the results came from is no
    /// longer the tab's: nothing shown may be read as the new one's. Drops
    /// results, sessions and queued work; returns the in-flight generation
    /// to cancel, whose late answer is then ignored.
    pub fn reset_for_connection_change(&mut self) -> Option<u64> {
        let generation = self.running.take().map(|r| r.generation);
        self.queue.clear();
        self.probes.clear();
        self.stopping = false;
        self.notice = None;
        self.anchor = None;
        self.results.iter_mut().for_each(|r| *r = None);
        self.lost_row = None;
        self.joins.clear();
        self.what_if = None;
        generation
    }

    /// Next request to send, or `None` when idle, one is already in flight,
    /// or the queue stopped at a stage that cannot run. `now_iso` freezes the
    /// time anchor on the first run of a query that uses `now()` / `ago()`.
    pub fn next_dispatch(&mut self, now_iso: impl FnOnce() -> String) -> Option<Dispatch> {
        if self.running.is_some() {
            return None;
        }
        if self.queue.is_empty() {
            return self.next_probe(now_iso);
        }
        let queued = self.queue.pop_front()?;
        let Some(stage) = self.plan.stages.get(queued.stage).cloned() else {
            // Queued against a plan that has since shrunk: nothing left in
            // the queue can be trusted either.
            self.queue.clear();
            return None;
        };
        match &stage.eligibility {
            Eligibility::Refused(_) => {
                self.halt(Notice::StoppedAtRefusal { stage: stage.index }, stage.index);
                return None;
            }
            Eligibility::NeedsApproval(_) if !queued.approved => {
                self.halt(
                    Notice::StoppedAtApproval { stage: stage.index },
                    stage.index,
                );
                return None;
            }
            _ => {}
        }
        // No count request when the preview failed, or when it already
        // holds every row (its count is exact without asking again).
        if queued.phase == Phase::Count
            && self
                .result(stage.index)
                .is_none_or(StageResult::preview_complete)
        {
            return self.next_dispatch(now_iso);
        }
        if self.plan.uses_relative_time && self.anchor.is_none() {
            self.anchor = Some(now_iso());
        }
        let mode = match queued.phase {
            Phase::Preview => RequestMode::Preview { rows: PREVIEW_ROWS },
            Phase::Count => RequestMode::Count,
        };
        let request = match build_stage_request(
            &self.plan,
            &self.src,
            stage.index,
            mode,
            &self.options(queued.approved),
        ) {
            Ok(request) => request,
            Err(refusal) => {
                let seq = self.bump_seq();
                let result = StageResult {
                    stage_text: self.stage_text(stage.index).to_string(),
                    body: self.body_key(stage.index),
                    anchor: self.anchor.clone(),
                    request: String::new(),
                    count_request: None,
                    state: RunState::Failed(Failure::Refused(refusal)),
                    columns: Vec::new(),
                    rows: Vec::new(),
                    preview_rows: PREVIEW_ROWS,
                    exact_count: None,
                    count_state: None,
                    server_ms: None,
                    client_ms: None,
                    seq,
                };
                if let Some(slot) = self.results.get_mut(stage.index) {
                    *slot = Some(result);
                }
                self.halt(
                    Notice::StoppedAfterFailure { stage: stage.index },
                    stage.index,
                );
                return None;
            }
        };
        self.generation += 1;
        self.running = Some(Running {
            generation: self.generation,
            stage: stage.index,
            phase: queued.phase,
            kind: RunKind::Stage {
                stage_text: self.stage_text(stage.index).to_string(),
                body: self.body_key(stage.index),
            },
            anchor: self.anchor.clone(),
            request: request.clone(),
        });
        Some(Dispatch {
            generation: self.generation,
            stage: stage.index,
            phase: queued.phase,
            request,
            probe: None,
        })
    }

    fn next_probe(&mut self, now_iso: impl FnOnce() -> String) -> Option<Dispatch> {
        let job = self.probes.pop_front()?;
        if self.plan.uses_relative_time && self.anchor.is_none() {
            self.anchor = Some(now_iso());
        }
        let (stage, phase) = match job.target {
            ProbeTarget::LostRow { stage } | ProbeTarget::Join { stage, .. } => {
                (stage, Phase::Preview)
            }
            ProbeTarget::WhatIf { stage, slot } => (stage, slot.phase),
        };
        self.generation += 1;
        self.running = Some(Running {
            generation: self.generation,
            stage,
            phase,
            kind: RunKind::Probe(job.target),
            anchor: self.anchor.clone(),
            request: job.request.clone(),
        });
        Some(Dispatch {
            generation: self.generation,
            stage,
            phase,
            request: job.request,
            probe: Some(job.target),
        })
    }

    fn bump_seq(&mut self) -> u64 {
        self.next_seq += 1;
        self.next_seq
    }

    fn outcome_state(&self, outcome: &RequestOutcome) -> RunState {
        match &outcome.end {
            Ending::Completed => RunState::Ok,
            Ending::Canceled { confirmed } => RunState::Canceled {
                confirmed: *confirmed,
            },
            // A Stop that the server answered with an error is still a stop.
            Ending::Error(_) | Ending::Unreachable(_) if self.stopping => {
                RunState::Canceled { confirmed: false }
            }
            Ending::NotConnected => RunState::Failed(Failure::NotConnected),
            Ending::TimedOut => RunState::Failed(Failure::ClientTimeout {
                secs: SERVER_TIMEOUT_SECS + CLIENT_GRACE_SECS,
            }),
            Ending::Lost => RunState::Failed(Failure::Lost),
            Ending::Unreachable(detail) => RunState::Failed(Failure::Unreachable(detail.clone())),
            Ending::Error(message) if !outcome.rows.is_empty() => {
                RunState::Partial(message.clone())
            }
            Ending::Error(message) => RunState::Failed(classify_failure(message)),
        }
    }

    /// Apply a finished request. Ignored unless it is the one in flight. A
    /// failed or canceled preview drops everything still queued; a failed
    /// count only marks its stage (its preview rows are still good).
    pub fn on_outcome(&mut self, generation: u64, outcome: RequestOutcome) -> bool {
        let Some(running) = self.running.take_if(|r| r.generation == generation) else {
            return false;
        };
        let (run_text, run_body) = match running.kind {
            RunKind::Probe(target) => {
                self.on_probe_outcome(target, outcome);
                return true;
            }
            RunKind::Stage { stage_text, body } => (stage_text, body),
        };
        let state = self.outcome_state(&outcome);
        let stage = running.stage;
        let still_same = stage < self.plan.stages.len() && self.stage_text(stage) == run_text;
        let ok = matches!(state, RunState::Ok);
        let phase = running.phase;
        match phase {
            Phase::Preview => {
                let seq = self.bump_seq();
                let result = StageResult {
                    stage_text: run_text,
                    body: run_body,
                    anchor: running.anchor,
                    request: running.request,
                    count_request: None,
                    state,
                    columns: outcome.columns,
                    rows: outcome.rows,
                    preview_rows: PREVIEW_ROWS,
                    exact_count: None,
                    count_state: None,
                    server_ms: outcome.server_ms,
                    client_ms: Some(outcome.client_ms),
                    seq,
                };
                if still_same && let Some(slot) = self.results.get_mut(stage) {
                    *slot = Some(result);
                }
            }
            Phase::Count => {
                let count = outcome
                    .rows
                    .first()
                    .and_then(|row| row.first())
                    .and_then(cell_count);
                if let Some(result) = self.results.get_mut(stage).and_then(Option::as_mut)
                    && result.body == run_body
                {
                    result.count_request = Some(running.request);
                    match (&state, count) {
                        (RunState::Ok, Some(n)) => {
                            result.exact_count = Some(n);
                            result.count_state = None;
                        }
                        (RunState::Ok, None) => {
                            result.count_state = Some(RunState::Failed(Failure::CountUnreadable))
                        }
                        _ => result.count_state = Some(state.clone()),
                    }
                }
            }
        }
        if !ok {
            if self.stopping {
                self.queue.clear();
            } else if phase == Phase::Preview && still_same {
                self.halt(Notice::StoppedAfterFailure { stage }, stage);
            } else if phase == Phase::Preview {
                // The stage it ran for was edited away: nothing to point at.
                self.queue.clear();
                self.probes.clear();
            }
        } else if phase == Phase::Preview && still_same && self.only_empty_stages_queued(stage) {
            self.halt(Notice::StoppedAfterEmpty { stage }, stage);
        }
        if self.queue.is_empty() {
            self.stopping = false;
        }
        true
    }

    /// `stage` just returned no rows (exactly: the preview was complete),
    /// later stages are queued, and each of them keeps an empty input
    /// empty, so their previews could only be empty too. A `union`, an
    /// outer join or a `summarize` without `by` can add rows, so a queue
    /// holding one runs on.
    fn only_empty_stages_queued(&self, stage: usize) -> bool {
        let empty = self
            .result(stage)
            .is_some_and(|r| r.rows.is_empty() && r.preview_complete());
        empty
            && self.queue.iter().any(|q| q.stage > stage)
            && self.queue.iter().all(|q| {
                q.stage == stage
                    || (q.stage > stage
                        && self.plan.stages.get(q.stage).is_some_and(|p| p.keeps_empty))
            })
    }

    /// The earliest stage before `stage` whose current result is exactly
    /// empty, so `stage` started from an empty input.
    pub fn empty_upstream(&self, stage: usize) -> Option<usize> {
        (0..stage).find(|&i| {
            !self.is_stale(i)
                && self
                    .result(i)
                    .is_some_and(|r| r.rows.is_empty() && r.preview_complete())
        })
    }
}

// ---- detectives -----------------------------------------------------------

impl DebuggerModel {
    fn on_probe_outcome(&mut self, target: ProbeTarget, outcome: RequestOutcome) {
        let state = self.outcome_state(&outcome);
        let ok = state.has_rows() || state == RunState::Ok;
        let stage = match target {
            ProbeTarget::LostRow { stage } => {
                if let Some(l) = &mut self.lost_row {
                    l.on_outcome(stage, &state, &outcome);
                    if let Some(gone) = l.first_gone() {
                        // Answered: the rest of this run is moot.
                        self.probes
                            .retain(|j| !matches!(j.target, ProbeTarget::LostRow { .. }));
                        self.selected = Some(gone);
                    }
                }
                stage
            }
            ProbeTarget::Join { stage, index, .. } => {
                if let Some(j) = self.joins.get_mut(&stage) {
                    j.on_outcome(index, state.clone(), outcome);
                }
                stage
            }
            ProbeTarget::WhatIf { stage, slot } => {
                if let Some(w) = self.what_if.as_mut().filter(|w| w.stage() == stage) {
                    w.on_outcome(slot, state.clone(), outcome);
                }
                stage
            }
        };
        if !ok {
            if !self.stopping {
                self.queue.clear();
                self.probes.clear();
                self.notice = Some(Notice::StoppedAfterFailure { stage });
            } else {
                self.probes.clear();
            }
        }
        if self.probes.is_empty() && self.queue.is_empty() {
            self.stopping = false;
        }
    }

    fn can_probe(&self) -> bool {
        !self.is_busy() && self.plan.refusal.is_none() && !self.plan.stages.is_empty()
    }

    // ---- Lost Row Detective ------------------------------------------------

    pub fn lost_row(&self) -> Option<&LostRowSession> {
        self.lost_row.as_ref()
    }

    /// Follow `key` from the source: plans every stage's probe and sends the
    /// first batch (one at a time, stopping at the first Gone stage).
    pub fn start_lost_row(&mut self, key: KeySpec) {
        if !self.can_probe() {
            return;
        }
        self.lost_row = Some(LostRowSession::new(
            &self.plan,
            &self.src,
            key,
            &self.options(false),
        ));
        self.start();
        self.queue_lost_row_batch();
    }

    fn queue_lost_row_batch(&mut self) {
        let Some(l) = &self.lost_row else {
            return;
        };
        for (stage, request) in l.next_batch(PROBES_PER_RUN) {
            self.probes.push_back(ProbeJob {
                target: ProbeTarget::LostRow { stage },
                request,
            });
        }
    }

    /// Check the next batch of stages after a capped run.
    pub fn continue_lost_row(&mut self) {
        if !self.can_probe()
            || self
                .lost_row
                .as_ref()
                .is_none_or(|l| l.scope() != self.scope)
        {
            return;
        }
        self.start();
        self.queue_lost_row_batch();
    }

    /// "Allow once" for the probes waiting on approval in this run.
    pub fn approve_lost_row(&mut self) {
        if !self.can_probe() {
            return;
        }
        let opts = self.options(false);
        let (plan, src, scope) = (&self.plan, &self.src, &self.scope);
        let Some(l) = self.lost_row.as_mut().filter(|l| l.scope() == scope) else {
            return;
        };
        l.approve(plan, src, &opts);
        self.start();
        self.queue_lost_row_batch();
    }

    pub fn end_lost_row(&mut self) {
        self.probes
            .retain(|j| !matches!(j.target, ProbeTarget::LostRow { .. }));
        self.lost_row = None;
    }

    /// The lost-row session was planned against other editor text.
    pub fn lost_row_stale(&self) -> bool {
        self.lost_row
            .as_ref()
            .is_some_and(|l| l.scope() != self.scope)
    }

    // ---- Join Detective ----------------------------------------------------

    pub fn is_join_stage(&self, stage: usize) -> bool {
        stage > 0
            && self
                .plan
                .stages
                .get(stage)
                .is_some_and(|s| matches!(s.operator.as_str(), "join" | "lookup"))
    }

    /// Build (nothing is sent) the join session of `stage` when it has none
    /// or its unanswered one was planned against other text. Called when a
    /// join stage is selected or the text changes, never from render.
    pub fn prepare_join(&mut self, stage: usize) {
        if !self.is_join_stage(stage) {
            return;
        }
        let fresh = self
            .joins
            .get(&stage)
            .is_some_and(|j| j.scope() == self.scope || j.has_answers());
        let probing = self
            .running_probe()
            .is_some_and(|p| matches!(p, ProbeTarget::Join { stage: s, .. } if s == stage));
        if !fresh && !probing {
            let session = JoinSession::new(&self.plan, &self.src, stage, &self.options(false));
            self.joins.insert(stage, session);
        }
    }

    /// The join session of `stage`, if one was prepared or run.
    pub fn join(&self, stage: usize) -> Option<&JoinSession> {
        self.joins.get(&stage)
    }

    /// The join session of `stage` was planned against other query text.
    pub fn join_stale(&self, stage: usize) -> bool {
        self.joins
            .get(&stage)
            .is_some_and(|j| j.scope() != self.scope)
    }

    /// Run the bounded probe set of the join at `stage`; `approved` is
    /// "Allow once" for a cross-cluster / external right side.
    pub fn run_join_checks(&mut self, stage: usize, approved: bool) {
        if !self.can_probe() || !self.is_join_stage(stage) {
            return;
        }
        let opts = self.options(false);
        let mut session = JoinSession::new(&self.plan, &self.src, stage, &opts);
        if approved {
            session.approve(&self.plan, &self.src, &opts);
        }
        // The left input is the previous stage's output: when the stage
        // list already holds its exact, current count, do not buy it again.
        if let Some(left) = stage.checked_sub(1)
            && self
                .plan
                .stages
                .get(left)
                .is_some_and(|s| s.output_stage == left)
            && !self.is_stale(left)
            && let Some(obs) = self.count_observation(left)
            && obs.provenance == Provenance::Exact
        {
            session.answer_known_count(JoinProbeKind::RowCount(JoinSide::Left), obs.rows);
        }
        let pending = session.pending();
        // Replacing the session orphans any of its probes still queued.
        self.probes
            .retain(|j| !matches!(j.target, ProbeTarget::Join { stage: s, .. } if s == stage));
        self.joins.insert(stage, session);
        self.start();
        for (index, kind, request) in pending {
            self.probes.push_back(ProbeJob {
                target: ProbeTarget::Join { stage, index, kind },
                request,
            });
        }
    }

    // ---- What-if -----------------------------------------------------------

    pub fn what_if(&self) -> Option<&WhatIfSession> {
        self.what_if.as_ref()
    }

    /// Open the inline editor for `stage`, prefilled with its text.
    pub fn start_what_if(&mut self, stage: usize) {
        if stage >= self.plan.stages.len() || self.plan.refusal.is_some() {
            return;
        }
        if self.what_if.as_ref().is_some_and(|w| w.stage() == stage) {
            return;
        }
        self.probes
            .retain(|j| !matches!(j.target, ProbeTarget::WhatIf { .. }));
        self.what_if = Some(WhatIfSession::new(stage, self.stage_text(stage)));
    }

    pub fn set_what_if_candidate(&mut self, text: &str) {
        if let Some(w) = &mut self.what_if {
            w.set_candidate(text);
        }
    }

    pub fn set_what_if_keys(&mut self, keys: Vec<String>) {
        if let Some(w) = &mut self.what_if {
            w.set_key_columns(keys);
        }
    }

    /// Run original and candidate under the same frozen time and options
    /// (plus exact counts when Count is on). `approved` holds the approval
    /// reasons allowed once for this run. The original side reuses the
    /// stage's own current result instead of buying it again.
    pub fn run_what_if(
        &mut self,
        approved: &[ApprovalReason],
        now_iso: impl FnOnce() -> String,
    ) -> Result<(), WhatIfError> {
        if !self.can_probe() {
            return Ok(());
        }
        if self.plan.uses_relative_time && self.anchor.is_none() {
            self.anchor = Some(now_iso());
        }
        let opts = self.options(false);
        let count = self.count_enabled;
        let Some(stage) = self.what_if.as_ref().map(WhatIfSession::stage) else {
            return Ok(());
        };
        let reuse = self
            .results
            .get(stage)
            .and_then(Option::as_ref)
            .filter(|_| !self.is_stale(stage));
        let (plan, src) = (&self.plan, &self.src);
        let Some(w) = self.what_if.as_mut() else {
            return Ok(());
        };
        let requests = w.prepare(plan, src, &opts, count, approved, reuse)?;
        self.start();
        for (slot, request) in requests {
            self.probes.push_back(ProbeJob {
                target: ProbeTarget::WhatIf { stage, slot },
                request,
            });
        }
        Ok(())
    }

    /// The editor text with the candidate written in, re-validated against
    /// the current text. The session closes on success.
    pub fn apply_what_if(&mut self) -> Result<String, ApplyError> {
        let Some(w) = &self.what_if else {
            return Err(ApplyError::StageChanged);
        };
        let text = w.apply(&self.plan, &self.src)?;
        self.discard_what_if();
        Ok(text)
    }

    /// Close the comparison; the editor is never touched.
    pub fn discard_what_if(&mut self) {
        self.probes
            .retain(|j| !matches!(j.target, ProbeTarget::WhatIf { .. }));
        self.what_if = None;
    }

    pub fn what_if_stale(&self) -> bool {
        self.what_if
            .as_ref()
            .is_some_and(|w| w.is_stale(&self.scope))
    }
}

/// A request error as the debugger reports it: a transport failure is not
/// a server message, because no server answered.
///
/// Errors that arrive through the event stream are text only, so the
/// transport kind is recognised by the prefix `StudioError::Connection`
/// itself renders (taken from the type, not spelled out here); the direct
/// `execute` error path is classified from the typed error in `run.rs`.
pub fn classify_failure(message: &str) -> Failure {
    static PREFIX: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let prefix =
        PREFIX.get_or_init(|| sqlly_core::StudioError::Connection(String::new()).to_string());
    match message.strip_prefix(prefix.as_str()) {
        Some(detail) => Failure::Unreachable(detail.trim().to_string()),
        None => Failure::Server(message.to_string()),
    }
}

pub(super) fn cell_count(cell: &CellValue) -> Option<u64> {
    match cell {
        CellValue::I64(n) => u64::try_from(*n).ok(),
        CellValue::F64(f) if *f >= 0.0 && f.fract() == 0.0 => Some(*f as u64),
        CellValue::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// `−88.7%` / `+12.0%` / `0.0%` for a `cur / prev` ratio. A stage that
/// keeps a few rows of millions reads `−99.9%+`, never `−100.0%`: rounding
/// must not make a non-empty stage look empty.
pub fn format_change(ratio: f64) -> String {
    let pct = (ratio - 1.0) * 100.0;
    let rounded = (pct * 10.0).round() / 10.0;
    if ratio > 0.0 && rounded <= -100.0 {
        "\u{2212}99.9%+".to_string()
    } else if rounded == 0.0 {
        "0.0%".to_string()
    } else if rounded < 0.0 {
        format!("\u{2212}{:.1}%", -rounded)
    } else {
        format!("+{rounded:.1}%")
    }
}

/// `2026-12-07T14:02:31Z` for a UTC instant (the `query_now` form).
pub fn anchor_iso(now: chrono::DateTime<chrono::Utc>) -> String {
    now.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// `2026-12-07 14:02` for display beside "UTC".
pub fn anchor_display(iso: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(iso)
        .map(|d| d.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|_| iso.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kql_debugger::lost_row::PresenceKind;
    use crate::kql_debugger::what_if::Side;
    use sqlly_lang::kql::debug_plan::ApprovalReason;
    use sqlly_lang::kql::join_detective::{JoinMultiplication, JoinProbeKind, JoinSide};
    use sqlly_lang::kql::json_path::Literal;

    const SPEC: &str = "Events\n| where Timestamp > ago(7d)\n| where Severity == \"Error\"\n| summarize count() by Service\n| top 10 by count_";
    const NOW: &str = "2026-12-07T14:02:00Z";

    fn now() -> String {
        NOW.to_string()
    }

    fn rows(n: usize) -> RequestOutcome {
        RequestOutcome {
            columns: vec![ResultColumn {
                name: "Service".into(),
                data_type: "string".into(),
                nullable: true,
            }],
            rows: (0..n)
                .map(|i| vec![CellValue::String(format!("s{i}"))])
                .collect(),
            client_ms: 12,
            ..Default::default()
        }
    }

    fn count(n: i64) -> RequestOutcome {
        RequestOutcome {
            columns: vec![ResultColumn {
                name: "Count".into(),
                data_type: "long".into(),
                nullable: false,
            }],
            rows: vec![vec![CellValue::I64(n)]],
            ..Default::default()
        }
    }

    /// Drive the queue to completion, answering every request with `answer`.
    fn drain(m: &mut DebuggerModel, mut answer: impl FnMut(&Dispatch) -> RequestOutcome) -> usize {
        let mut sent = 0;
        while let Some(d) = m.next_dispatch(now) {
            assert!(m.next_dispatch(now).is_none(), "one request at a time");
            sent += 1;
            let o = answer(&d);
            assert!(m.on_outcome(d.generation, o));
        }
        sent
    }

    #[test]
    fn idle_running_ok_and_preview_provenance() {
        let mut m = DebuggerModel::new(SPEC, 0);
        assert_eq!(m.stages().len(), 5);
        assert_eq!(m.row_status(0), RowStatus::Pending);
        m.run_selected(false);
        assert_eq!(m.row_status(0), RowStatus::Queued);
        let d = m.next_dispatch(now).unwrap();
        assert_eq!(d.stage, 0);
        assert_eq!(d.phase, Phase::Preview);
        assert!(
            d.request
                .starts_with("set query_now = datetime(2026-12-07T14:02:00Z);")
        );
        assert!(d.request.ends_with("Events\n| take 200"));
        assert_eq!(m.row_status(0), RowStatus::Running);
        assert!(m.on_outcome(d.generation, rows(200)));
        assert_eq!(m.row_status(0), RowStatus::Ok);
        let obs = m.count_observation(0).unwrap();
        assert_eq!(obs.provenance, Provenance::PreviewLowerBound);
        assert_eq!(obs.rows, 200);
        assert!(!m.is_busy());
        // A preview is never compared.
        assert_eq!(m.change_vs_previous(1), None);
    }

    #[test]
    fn preview_under_the_cap_is_an_exact_count() {
        let mut m = DebuggerModel::new(SPEC, 0);
        m.run_all();
        let mut sizes = [200usize, 150, 30, 12, 10].into_iter();
        drain(&mut m, |_| rows(sizes.next().unwrap()));
        // At the cap: only a lower bound.
        let first = m.count_observation(0).unwrap();
        assert_eq!(first.provenance, Provenance::PreviewLowerBound);
        assert_eq!(first.rows, 200);
        // Under the cap: every row came back, so the count is exact.
        let second = m.count_observation(1).unwrap();
        assert_eq!(second.provenance, Provenance::Exact);
        assert_eq!(second.rows, 150);
        assert_eq!(
            m.count_observation(2).unwrap().provenance,
            Provenance::Exact
        );
        // Change needs exact counts on both sides.
        assert_eq!(m.change_vs_previous(1), None);
        let r = m.change_vs_previous(2).unwrap();
        assert!((r - 30.0 / 150.0).abs() < 1e-9);
    }

    #[test]
    fn partial_preview_under_the_cap_stays_a_lower_bound() {
        let mut m = DebuggerModel::new(SPEC, 0);
        m.run_selected(false);
        let d = m.next_dispatch(now).unwrap();
        let mut o = rows(5);
        o.end = Ending::Error("E_RUNAWAY_QUERY".into());
        assert!(m.on_outcome(d.generation, o));
        assert!(matches!(m.result(0).unwrap().state, RunState::Partial(_)));
        assert_eq!(
            m.count_observation(0).unwrap().provenance,
            Provenance::PreviewLowerBound
        );
    }

    #[test]
    fn count_toggle_adds_exact_counts_and_change() {
        let mut m = DebuggerModel::new(SPEC, 0);
        m.set_count_enabled(true);
        m.run_all();
        let mut counts = [12_400_000i64, 1_400_000, 1_400_000, 12, 10].into_iter();
        let sent = drain(&mut m, |d| match d.phase {
            Phase::Preview => rows(200),
            Phase::Count => {
                assert!(d.request.ends_with("| count"));
                count(counts.next().unwrap())
            }
        });
        assert_eq!(sent, 10);
        assert_eq!(
            m.count_observation(1).unwrap().provenance,
            Provenance::Exact
        );
        let r = m.change_vs_previous(1).unwrap();
        assert_eq!(format_change(r), "\u{2212}88.7%");
        assert_eq!(m.change_vs_previous(0), None);
        assert!(m.result(1).unwrap().count_request.is_some());
    }

    #[test]
    fn complete_previews_skip_their_count_request() {
        let mut m = DebuggerModel::new(SPEC, 0);
        m.set_count_enabled(true);
        m.run_all();
        // No stage is empty, so Run all never stops early here.
        let mut sizes = [200usize, 3, 2, 1, 1].into_iter();
        let sent = drain(&mut m, |d| match d.phase {
            Phase::Preview => rows(sizes.next().unwrap()),
            Phase::Count => {
                assert_eq!(d.stage, 0, "only the capped preview needs a count");
                count(5_000)
            }
        });
        assert_eq!(sent, 6, "5 previews + 1 count");
        assert!(m.result(0).unwrap().count_request.is_some());
        assert!(m.result(1).unwrap().count_request.is_none());
        let obs = m.count_observation(1).unwrap();
        assert_eq!((obs.rows, obs.provenance), (3, Provenance::Exact));
    }

    #[test]
    fn a_failed_count_marks_its_stage_and_run_all_goes_on() {
        let mut m = DebuggerModel::new(SPEC, 0);
        m.set_count_enabled(true);
        m.run_all();
        let sent = drain(&mut m, |d| match (d.phase, d.stage) {
            (Phase::Preview, _) => rows(200),
            (Phase::Count, 1) => RequestOutcome {
                end: Ending::Error("Request timed out".into()),
                ..Default::default()
            },
            (Phase::Count, _) => count(9_000),
        });
        assert_eq!(sent, 10, "every stage still ran, with its count");
        assert_eq!(m.notice(), None, "a count failure does not stop Run all");
        assert_eq!(m.row_status(1), RowStatus::CountFailed);
        assert_eq!(m.row_status(2), RowStatus::Ok);
        let obs = m.count_observation(1).unwrap();
        assert_eq!(obs.provenance, Provenance::PreviewLowerBound);
        assert!(m.result(1).unwrap().count_failed());
        // A preview failure still halts.
        let mut m = DebuggerModel::new(SPEC, 0);
        m.set_count_enabled(true);
        m.run_all();
        let d = m.next_dispatch(now).unwrap();
        m.on_outcome(
            d.generation,
            RequestOutcome {
                end: Ending::Error("boom".into()),
                ..Default::default()
            },
        );
        assert!(m.next_dispatch(now).is_none());
        assert_eq!(m.notice(), Some(Notice::StoppedAfterFailure { stage: 0 }));
    }

    #[test]
    fn run_all_stops_after_no_rows_only_when_no_later_stage_can_add_any() {
        // Stage 3 returns nothing; summarize ... by and top keep it empty.
        let mut m = DebuggerModel::new(SPEC, 0);
        m.run_all();
        let sent = drain(&mut m, |d| if d.stage == 2 { rows(0) } else { rows(5) });
        assert_eq!(sent, 3, "stages 4 and 5 are not sent");
        assert_eq!(m.notice(), Some(Notice::StoppedAfterEmpty { stage: 2 }));
        assert_eq!(m.selected(), Some(2));
        assert_eq!(m.row_status(3), RowStatus::Pending);
        // A union after the empty stage can add rows, so Run all goes on,
        // and the later stage knows its input was empty.
        let src = "Events\n| where Severity == \"Error\"\n| union Other\n| where x > 1";
        let mut m = DebuggerModel::new(src, 0);
        m.run_all();
        let sent = drain(&mut m, |d| if d.stage == 1 { rows(0) } else { rows(3) });
        assert_eq!(sent, 4);
        assert_eq!(m.notice(), None);
        assert_eq!(m.empty_upstream(2), Some(1));
        assert_eq!(m.empty_upstream(1), None);
        // A full preview page is not an exact zero, and Run stage alone
        // has nothing queued to stop.
        let mut m = DebuggerModel::new(SPEC, 0);
        m.select(2);
        m.run_selected(false);
        drain(&mut m, |_| rows(0));
        assert_eq!(m.notice(), None);
    }

    #[test]
    fn failure_cancels_the_rest_of_the_queue() {
        let mut m = DebuggerModel::new(SPEC, 0);
        m.run_all();
        let d = m.next_dispatch(now).unwrap();
        m.on_outcome(d.generation, rows(5));
        let d = m.next_dispatch(now).unwrap();
        assert_eq!(d.stage, 1);
        m.on_outcome(
            d.generation,
            RequestOutcome {
                end: Ending::Error("Semantic error: 'Timestamp' unknown".into()),
                ..Default::default()
            },
        );
        assert!(m.next_dispatch(now).is_none());
        assert_eq!(m.row_status(1), RowStatus::Failed);
        assert_eq!(m.row_status(2), RowStatus::Pending);
        assert_eq!(m.notice(), Some(Notice::StoppedAfterFailure { stage: 1 }));
        assert_eq!(m.selected(), Some(1));
        assert!(matches!(
            m.result(1).unwrap().state,
            RunState::Failed(Failure::Server(ref s)) if s.contains("Semantic")
        ));
    }

    #[test]
    fn transport_errors_are_not_server_messages() {
        assert_eq!(
            classify_failure("Connection error: timed out talking to https://x: boom"),
            Failure::Unreachable("timed out talking to https://x: boom".into())
        );
        assert_eq!(
            classify_failure("Semantic error: 'x' unknown"),
            Failure::Server("Semantic error: 'x' unknown".into())
        );
    }

    #[test]
    fn partial_keeps_rows_with_the_message() {
        let mut m = DebuggerModel::new(SPEC, 0);
        m.run_selected(false);
        let d = m.next_dispatch(now).unwrap();
        let mut o = rows(4);
        o.end = Ending::Error("partial query failure".into());
        m.on_outcome(d.generation, o);
        assert_eq!(m.row_status(0), RowStatus::Partial);
        assert_eq!(m.result(0).unwrap().rows.len(), 4);
    }

    #[test]
    fn stop_cancels_in_flight_and_queued() {
        let mut m = DebuggerModel::new(SPEC, 0);
        m.run_all();
        let d = m.next_dispatch(now).unwrap();
        assert_eq!(m.stop(), Some(d.generation));
        assert!(m.next_dispatch(now).is_none(), "queue dropped");
        m.on_outcome(
            d.generation,
            RequestOutcome {
                end: Ending::Canceled { confirmed: true },
                ..Default::default()
            },
        );
        assert_eq!(m.row_status(0), RowStatus::Canceled);
        assert_eq!(
            m.result(0).unwrap().state,
            RunState::Canceled { confirmed: true }
        );
        assert_eq!(m.notice(), Some(Notice::StoppedByUser));
        assert!(!m.is_busy());
        // An error that lands after Stop reads as a client-side cancel.
        m.run_selected(false);
        let d = m.next_dispatch(now).unwrap();
        m.stop();
        m.on_outcome(
            d.generation,
            RequestOutcome {
                end: Ending::Error("aborted".into()),
                ..Default::default()
            },
        );
        assert_eq!(
            m.result(0).unwrap().state,
            RunState::Canceled { confirmed: false }
        );
        // Stop while idle does nothing.
        assert_eq!(m.stop(), None);
    }

    #[test]
    fn stale_generation_is_ignored() {
        let mut m = DebuggerModel::new(SPEC, 0);
        m.run_selected(false);
        let d = m.next_dispatch(now).unwrap();
        assert!(!m.on_outcome(d.generation + 7, rows(1)));
        assert!(m.is_running());
    }

    #[test]
    fn step_runs_selected_then_next() {
        let mut m = DebuggerModel::new(SPEC, 0);
        m.step();
        let d = m.next_dispatch(now).unwrap();
        assert_eq!(d.stage, 0, "first step runs the unrun selected stage");
        m.on_outcome(d.generation, rows(1));
        m.step();
        let d = m.next_dispatch(now).unwrap();
        assert_eq!((d.stage, m.selected()), (1, Some(1)));
        m.on_outcome(d.generation, rows(1));
        m.select(4);
        m.step();
        assert_eq!(m.next_dispatch(now).unwrap().stage, 4);
    }

    #[test]
    fn run_all_is_capped_and_continues() {
        let src = format!("T{}", "\n| where x > 1".repeat(8));
        let mut m = DebuggerModel::new(&src, 0);
        assert_eq!(m.stages().len(), 9);
        m.run_all();
        assert_eq!(
            m.notice(),
            Some(Notice::RunAllCapped {
                first: 0,
                last: 4,
                total: 9
            })
        );
        assert_eq!(drain(&mut m, |_| rows(1)), MAX_AUTO_STAGES);
        m.run_all();
        assert_eq!(
            m.notice(),
            Some(Notice::RunAllCapped {
                first: 5,
                last: 8,
                total: 9
            })
        );
        assert_eq!(drain(&mut m, |_| rows(1)), 4);
        // Everything current: Run all starts over from the first stage.
        m.run_all();
        assert_eq!(m.next_dispatch(now).unwrap().stage, 0);
    }

    #[test]
    fn short_pipelines_run_all_without_a_cap_notice() {
        let mut m = DebuggerModel::new(SPEC, 0);
        m.run_all();
        assert_eq!(m.notice(), None);
        assert_eq!(drain(&mut m, |_| rows(1)), 5);
    }

    #[test]
    fn refused_stage_stops_the_queue() {
        let src = "T | where a > 1 | fork (take 1) (count) | project x";
        let mut m = DebuggerModel::new(src, 0);
        m.run_all();
        assert_eq!(drain(&mut m, |_| rows(1)), 2);
        assert_eq!(m.notice(), Some(Notice::StoppedAtRefusal { stage: 2 }));
        assert_eq!(m.row_status(2), RowStatus::Refused);
        assert_eq!(m.selected(), Some(2));
    }

    #[test]
    fn approval_applies_to_one_run_only() {
        let src = "cluster('other').database('db').T | where x == 1";
        let mut m = DebuggerModel::new(src, 0);
        assert_eq!(m.row_status(0), RowStatus::NeedsApproval);
        m.run_selected(false);
        assert!(m.next_dispatch(now).is_none());
        assert_eq!(m.notice(), Some(Notice::StoppedAtApproval { stage: 0 }));
        // Allow once.
        m.run_selected(true);
        let d = m.next_dispatch(now).unwrap();
        m.on_outcome(d.generation, rows(2));
        assert_eq!(m.row_status(0), RowStatus::Ok);
        // The approval is not remembered: the next stage asks again.
        m.step();
        assert!(m.next_dispatch(now).is_none());
        assert_eq!(m.notice(), Some(Notice::StoppedAtApproval { stage: 1 }));
        // And so does re-running the approved stage.
        m.select(0);
        m.run_selected(false);
        assert!(m.next_dispatch(now).is_none());
        assert!(matches!(
            m.stages()[0].eligibility,
            Eligibility::NeedsApproval(ApprovalReason::CrossCluster)
        ));
    }

    #[test]
    fn edits_keep_results_marked_stale_and_remap_by_unchanged_stage_text() {
        let mut m = DebuggerModel::new(SPEC, 0);
        m.run_all();
        drain(&mut m, |_| rows(1));
        assert!((0..5).all(|i| !m.is_stale(i)));
        // Edit stage 1: stage 0 untouched and current; stage 1 dropped (its
        // text changed); later stages kept but stale (their prefix changed).
        let edited = SPEC.replace("ago(7d)", "ago(1d)");
        m.replan(&edited, 0);
        assert!(m.result(0).is_some() && !m.is_stale(0));
        assert!(m.result(1).is_none());
        assert!(m.result(2).is_some());
        assert_eq!(m.stale_reason(2), Some(StaleReason::Edited));
        assert_eq!(m.row_status(2), RowStatus::Ok);
        // Inserting a stage shifts indices: only unchanged texts re-map.
        let inserted = SPEC.replace("| where Severity", "| take 5\n| where Severity");
        m.replan(&inserted, 0);
        assert_eq!(m.stages().len(), 6);
        assert!(m.result(2).is_none(), "stage 2 is now `take 5`");
        // Edits never send anything.
        assert!(m.next_dispatch(now).is_none());
    }

    #[test]
    fn edits_drop_queued_but_not_in_flight() {
        let mut m = DebuggerModel::new(SPEC, 0);
        m.run_all();
        let d = m.next_dispatch(now).unwrap();
        m.replan(&format!("{SPEC} "), 0);
        assert!(m.is_running());
        m.on_outcome(d.generation, rows(1));
        assert!(m.next_dispatch(now).is_none(), "queued stages were dropped");
        assert!(m.result(0).is_some());
    }

    #[test]
    fn refreeze_marks_results_stale() {
        let mut m = DebuggerModel::new(SPEC, 0);
        assert!(m.plan().uses_relative_time);
        assert_eq!(m.anchor(), None);
        m.run_selected(false);
        let d = m.next_dispatch(now).unwrap();
        m.on_outcome(d.generation, rows(1));
        assert_eq!(m.anchor(), Some(NOW));
        assert!(!m.is_stale(0));
        m.refreeze("2026-12-07T15:00:00Z".into());
        assert_eq!(m.stale_reason(0), Some(StaleReason::TimeAnchor));
        assert_eq!(anchor_display(m.anchor().unwrap()), "2026-12-07 15:00");
        // Queries without now()/ago() never pin the anchor.
        let mut m = DebuggerModel::new("T | take 1", 0);
        m.run_selected(false);
        let d = m.next_dispatch(now).unwrap();
        assert!(!d.request.contains("query_now"));
        assert_eq!(m.anchor(), None);
    }

    #[test]
    fn plan_refusal_runs_nothing() {
        let mut m = DebuggerModel::new(".show tables", 0);
        assert!(m.plan().refusal.is_some());
        assert_eq!(m.selected(), None);
        m.run_selected(false);
        m.run_all();
        m.step();
        assert!(m.next_dispatch(now).is_none());
    }

    #[test]
    fn keyboard_selection_clamps() {
        let mut m = DebuggerModel::new(SPEC, 0);
        m.select_prev();
        assert_eq!(m.selected(), Some(0));
        for _ in 0..9 {
            m.select_next();
        }
        assert_eq!(m.selected(), Some(4));
        m.replan("T | take 1", 0);
        assert_eq!(m.selected(), Some(1));
    }

    #[test]
    fn schema_diff_needs_both_stages() {
        let mut m = DebuggerModel::new(SPEC, 0);
        m.run_all();
        drain(&mut m, |d| {
            let mut o = rows(1);
            if d.stage == 3 {
                o.columns.push(ResultColumn {
                    name: "count_".into(),
                    data_type: "long".into(),
                    nullable: false,
                });
            }
            o
        });
        assert!(m.schema_diff(0).is_none());
        let diff = m.schema_diff(3).unwrap();
        assert!(
            diff.iter()
                .any(|c| matches!(c, ColumnChange::Added { name, .. } if name == "count_"))
        );
        let diff = m.schema_diff(4).unwrap();
        assert!(
            diff.iter()
                .any(|c| matches!(c, ColumnChange::Removed { name, .. } if name == "count_"))
        );
    }

    #[test]
    fn warnings_show_after_a_run() {
        let mut m = DebuggerModel::new("T | take 10 | where a > 1", 0);
        m.select(1);
        m.run_selected(false);
        let d = m.next_dispatch(now).unwrap();
        m.on_outcome(d.generation, rows(1));
        assert_eq!(m.row_status(1), RowStatus::Warning);
    }

    #[test]
    fn formatting_helpers() {
        assert_eq!(format_change(1.0), "0.0%");
        assert_eq!(format_change(1.12), "+12.0%");
        // 6 of 1,402,311 rows left is not an empty stage.
        assert_eq!(format_change(6.0 / 1_402_311.0), "\u{2212}99.9%+");
        assert_eq!(format_change(0.0), "\u{2212}100.0%");
        let t = chrono::DateTime::parse_from_rfc3339("2026-12-07T14:02:31Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert_eq!(anchor_iso(t), "2026-12-07T14:02:31Z");
        assert_eq!(cell_count(&CellValue::String(" 42 ".into())), Some(42));
        assert_eq!(cell_count(&CellValue::I64(-1)), None);
    }

    // ---- detectives --------------------------------------------------------

    fn key(column: &str, value: Literal) -> KeySpec {
        KeySpec {
            column: column.into(),
            value,
        }
    }

    fn probe_of(d: &Dispatch) -> ProbeTarget {
        d.probe.expect("a detective probe")
    }

    #[test]
    fn lost_row_probes_one_at_a_time_and_stops_at_the_first_gone_stage() {
        let mut m = DebuggerModel::new(SPEC, 0);
        m.start_lost_row(key("Service", Literal::String("checkout".into())));
        let mut seen = Vec::new();
        let sent = drain(&mut m, |d| {
            let ProbeTarget::LostRow { stage } = probe_of(d) else {
                panic!("lost-row probe expected");
            };
            assert!(d.request.ends_with("| take 1"), "{}", d.request);
            seen.push(stage);
            if stage < 2 { rows(1) } else { rows(0) }
        });
        assert_eq!(seen, vec![0, 1, 2], "stops at the gone stage");
        assert_eq!(sent, 3);
        let l = m.lost_row().unwrap();
        assert_eq!(l.presence(0).unwrap().kind(), PresenceKind::Present);
        assert_eq!(l.presence(2).unwrap().kind(), PresenceKind::Gone);
        assert_eq!(l.first_gone(), Some(2));
        assert_eq!(m.selected(), Some(2), "the gone stage is selected");
        assert!(!m.is_busy());
        // Ending the session drops it.
        m.end_lost_row();
        assert!(m.lost_row().is_none());
    }

    #[test]
    fn lost_row_stop_and_failure_end_the_run() {
        let mut m = DebuggerModel::new(SPEC, 0);
        m.start_lost_row(key("Service", Literal::String("checkout".into())));
        let d = m.next_dispatch(now).unwrap();
        assert!(m.running_probe().is_some());
        assert_eq!(m.running_stage(), None, "probes are not stage runs");
        m.stop();
        m.on_outcome(
            d.generation,
            RequestOutcome {
                end: Ending::Canceled { confirmed: true },
                ..Default::default()
            },
        );
        assert!(
            m.next_dispatch(now).is_none(),
            "Stop drops the queued probes"
        );
        assert!(!m.is_busy());
        // A failing probe halts the rest.
        m.start_lost_row(key("Service", Literal::String("checkout".into())));
        let d = m.next_dispatch(now).unwrap();
        m.on_outcome(
            d.generation,
            RequestOutcome {
                end: Ending::Error("boom".into()),
                ..Default::default()
            },
        );
        assert!(m.next_dispatch(now).is_none());
        assert_eq!(m.notice(), Some(Notice::StoppedAfterFailure { stage: 0 }));
        assert_eq!(
            m.lost_row().unwrap().first_gone(),
            None,
            "a failure is never read as Gone"
        );
    }

    #[test]
    fn lost_row_ambiguous_after_project_and_refused_plan() {
        let mut m = DebuggerModel::new("T | project y | where y == 1", 0);
        m.start_lost_row(key("x", Literal::Long(7)));
        let sent = drain(&mut m, |_| rows(1));
        assert_eq!(sent, 1, "only the stage that still has the key is probed");
        let l = m.lost_row().unwrap();
        assert_eq!(l.presence(0).unwrap().kind(), PresenceKind::Present);
        assert_eq!(l.presence(1).unwrap().kind(), PresenceKind::Ambiguous);
        // A refused plan never starts a session.
        let mut refused = DebuggerModel::new(".show tables", 0);
        refused.start_lost_row(key("x", Literal::Long(7)));
        assert!(refused.lost_row().is_none());
        assert!(refused.next_dispatch(now).is_none());
    }

    #[test]
    fn lost_row_waits_for_allow_once() {
        let mut m = DebuggerModel::new("cluster('other').database('db').T | where x == 1", 0);
        m.start_lost_row(key("x", Literal::Long(1)));
        assert!(
            m.next_dispatch(now).is_none(),
            "nothing sent without approval"
        );
        assert!(m.lost_row().unwrap().needs_approval());
        m.approve_lost_row();
        let d = m.next_dispatch(now).expect("approved probe");
        assert!(matches!(d.probe, Some(ProbeTarget::LostRow { stage: 0 })));
    }

    #[test]
    fn join_checks_map_answers_to_findings() {
        let mut m = DebuggerModel::new("Orders | join (Customers) on CustomerId", 0);
        assert!(m.is_join_stage(1));
        assert!(!m.is_join_stage(0));
        m.prepare_join(1);
        let expected = m.join(1).unwrap().request_count();
        m.run_join_checks(1, false);
        let sent = drain(&mut m, |d| {
            let ProbeTarget::Join { kind, .. } = probe_of(d) else {
                panic!("join probe expected");
            };
            match kind {
                JoinProbeKind::RowCount(JoinSide::Left) => count(10),
                JoinProbeKind::RowCount(JoinSide::Right) => count(3),
                JoinProbeKind::JoinedRowCount => count(30),
                _ => rows(0),
            }
        });
        assert_eq!(sent, expected, "the button's count is what is sent");
        let f = m.join(1).unwrap().findings();
        assert_eq!(
            (f.left_rows, f.right_rows, f.joined_rows),
            (Some(10), Some(3), Some(30))
        );
        assert!(matches!(
            f.multiplication,
            Some(JoinMultiplication::Exact {
                multiplied: true,
                ..
            })
        ));
    }

    #[test]
    fn join_checks_make_the_join_stage_count_exact() {
        let mut m = DebuggerModel::new("Orders | join (Customers) on CustomerId", 0);
        m.run_all();
        drain(&mut m, |_| rows(200));
        assert_eq!(
            m.count_observation(1).unwrap().provenance,
            Provenance::PreviewLowerBound
        );
        m.run_join_checks(1, false);
        drain(&mut m, |d| match probe_of(d) {
            ProbeTarget::Join {
                kind: JoinProbeKind::JoinedRowCount,
                ..
            } => count(51_877),
            ProbeTarget::Join {
                kind: JoinProbeKind::RowCount(_),
                ..
            } => count(48_210),
            _ => rows(0),
        });
        let obs = m.count_observation(1).unwrap();
        assert_eq!((obs.rows, obs.provenance), (51_877, Provenance::Exact));
        // Editing the query retires the borrowed count.
        m.replan("Orders | join (Customers) on CustomerId | take 5", 0);
        assert_eq!(
            m.count_observation(1).unwrap().provenance,
            Provenance::PreviewLowerBound
        );
    }

    #[test]
    fn what_if_runs_both_sides_then_applies_or_discards() {
        let mut m = DebuggerModel::new(SPEC, 0);
        m.start_what_if(2);
        m.set_what_if_candidate("where Severity =~ \"Error\"");
        m.run_what_if(&[], now).unwrap();
        drain(&mut m, |d| {
            let ProbeTarget::WhatIf { slot, .. } = probe_of(d) else {
                panic!("what-if probe expected");
            };
            if slot.side == Side::Candidate {
                rows(3)
            } else {
                rows(2)
            }
        });
        let c = m.what_if().unwrap().comparison().unwrap();
        assert_eq!(c.diff.added_count, 1);
        assert_eq!(c.diff.removed_count, 0);
        // Discard leaves the text alone.
        m.discard_what_if();
        assert!(m.what_if().is_none());
        assert_eq!(m.src(), SPEC);
        // Apply rewrites only that stage.
        m.start_what_if(2);
        m.set_what_if_candidate("where Severity =~ \"Error\"");
        let text = m.apply_what_if().unwrap();
        assert_eq!(text, SPEC.replace("Severity ==", "Severity =~"));
        assert!(m.what_if().is_none(), "apply closes the session");
    }

    #[test]
    fn what_if_goes_stale_and_refuses_to_apply_over_an_edited_stage() {
        let mut m = DebuggerModel::new(SPEC, 0);
        m.start_what_if(2);
        m.set_what_if_candidate("where Severity =~ \"Error\"");
        assert!(!m.what_if_stale(), "nothing has run yet");
        m.run_what_if(&[], now).unwrap();
        drain(&mut m, |_| rows(2));
        assert!(!m.what_if_stale());
        // Another stage changes: the comparison is stale, but applying is
        // still safe.
        let edited = SPEC.replace("top 10", "top 5");
        m.replan(&edited, 0);
        assert!(m.what_if_stale());
        let text = m.apply_what_if().unwrap();
        assert!(text.contains("top 5") && text.contains("=~"), "{text}");
        // The stage itself changes: refused.
        m.start_what_if(2);
        m.set_what_if_candidate("where Severity =~ \"Error\"");
        m.replan(&edited.replace("\"Error\"", "\"Warning\""), 0);
        assert_eq!(m.apply_what_if(), Err(ApplyError::StageChanged));
    }

    /// The reviewer's crash: a preview fails after its stage was deleted.
    /// The selection must stay inside the plan (render indexes by it).
    #[test]
    fn a_late_failure_for_a_deleted_stage_never_selects_out_of_range() {
        let mut m = DebuggerModel::new(SPEC, 0);
        m.select(4);
        m.run_selected(false);
        let d = m.next_dispatch(now).unwrap();
        assert_eq!(d.stage, 4);
        // The last line is deleted while the request is in flight.
        let shorter = SPEC.replace("\n| top 10 by count_", "");
        m.replan(&shorter, 0);
        assert_eq!(m.stages().len(), 4);
        assert!(m.on_outcome(
            d.generation,
            RequestOutcome {
                end: Ending::Error("Semantic error".into()),
                ..Default::default()
            }
        ));
        assert!(m.selected().is_some_and(|s| s < m.stages().len()));
        assert_eq!(m.notice(), None, "no notice about a stage that is gone");
        assert!(!m.is_busy());
        // Halting directly at a stage past the end clamps too.
        m.halt(Notice::StoppedAfterFailure { stage: 9 }, 9);
        assert_eq!(m.selected(), Some(3));
    }

    #[test]
    fn an_edited_away_running_stage_is_abandoned_and_its_answer_ignored() {
        let mut m = DebuggerModel::new(SPEC, 0);
        m.select(4);
        m.run_selected(false);
        let d = m.next_dispatch(now).unwrap();
        assert_eq!(m.abandon_orphaned_run(), None, "still the same stage");
        m.replan(&SPEC.replace("top 10", "top 3"), 0);
        assert_eq!(m.abandon_orphaned_run(), Some(d.generation));
        assert!(!m.is_busy());
        assert!(!m.on_outcome(d.generation, rows(1)), "late answer ignored");
        assert!(m.result(4).is_none());
    }

    /// Moving the caret into another statement re-plans for it: nothing
    /// queued for, or learned about, the statement it left may carry over.
    #[test]
    fn a_caret_move_to_another_statement_drops_queue_results_and_sessions() {
        let two = format!("{SPEC};\nOther\n| take 1");
        let other_at = two.find("Other").unwrap();
        let mut m = DebuggerModel::new(&two, 0);
        assert_eq!(m.stages().len(), 5);
        m.run_all();
        let d = m.next_dispatch(now).unwrap();
        assert!(m.on_outcome(d.generation, rows(3)));
        m.start_what_if(2);
        m.lost_row = Some(LostRowSession::new(
            &m.plan,
            &m.src,
            key("Service", Literal::String("checkout".into())),
            &m.options(false),
        ));
        assert!(m.is_busy(), "later stages are still queued");
        m.replan(&two, other_at);
        assert_eq!(m.stages().len(), 2);
        assert!(
            !m.is_busy(),
            "the other statement's stages were never asked for"
        );
        assert!(m.next_dispatch(now).is_none());
        assert!(m.result(0).is_none() && m.result(1).is_none());
        assert!(m.what_if().is_none() && m.lost_row().is_none());
        assert_eq!(m.notice(), None);
    }

    /// A queue that outlives its plan (defensive) empties instead of leaving
    /// the panel busy with nothing in flight.
    #[test]
    fn a_queued_stage_past_the_plan_end_clears_the_queue() {
        let mut m = DebuggerModel::new(SPEC, 0);
        m.enqueue(7, false);
        m.enqueue(8, false);
        assert!(m.is_busy());
        assert!(m.next_dispatch(now).is_none());
        assert!(!m.is_busy());
    }

    #[test]
    fn join_sessions_are_kept_per_stage() {
        let src = "A | join (B) on Id | join (C) on Id";
        let mut m = DebuggerModel::new(src, 0);
        m.run_join_checks(1, false);
        drain(&mut m, |_| count(5));
        assert!(m.join(1).is_some_and(JoinSession::has_answers));
        // Looking at the other join neither replaces nor re-buys stage 1.
        m.prepare_join(2);
        m.prepare_join(1);
        assert!(m.join(2).is_some_and(|j| !j.has_answers()));
        assert!(m.join(1).is_some_and(JoinSession::has_answers));
        assert!(!m.is_busy());
        assert!(!m.join_stale(1));
        m.replan("A | join (B) on Id | join (C) on Key", 0);
        assert!(m.join_stale(1));
    }

    #[test]
    fn a_connection_change_drops_everything_and_ignores_the_late_answer() {
        let mut m = DebuggerModel::new(SPEC, 0);
        m.run_all();
        let d = m.next_dispatch(now).unwrap();
        assert!(m.on_outcome(d.generation, rows(3)));
        let d = m.next_dispatch(now).unwrap();
        assert_eq!(m.reset_for_connection_change(), Some(d.generation));
        assert!(!m.is_busy());
        assert!((0..5).all(|i| m.result(i).is_none()));
        assert_eq!(m.anchor(), None);
        assert!(!m.on_outcome(d.generation, rows(9)));
        assert!(m.result(1).is_none(), "the old database's rows never land");
    }

    #[test]
    fn what_if_reuses_the_stage_result_for_the_original_side() {
        let mut m = DebuggerModel::new(SPEC, 0);
        m.select(2);
        m.run_selected(false);
        drain(&mut m, |_| rows(2));
        m.start_what_if(2);
        m.set_what_if_candidate("where Severity =~ \"Error\"");
        m.run_what_if(&[], now).unwrap();
        let sent = drain(&mut m, |d| {
            let ProbeTarget::WhatIf { slot, .. } = probe_of(d) else {
                panic!("what-if probe expected");
            };
            assert_eq!(slot.side, Side::Candidate, "the original is not re-run");
            rows(3)
        });
        assert_eq!(sent, 1);
        let c = m.what_if().unwrap().comparison().unwrap();
        assert_eq!((c.diff.added_count, c.diff.removed_count), (1, 0));
    }

    /// Allowing one reason never covers another: a candidate that reaches a
    /// different cluster is asked about by name.
    #[test]
    fn what_if_approval_is_per_reason() {
        let src = "T | where x in ((externaldata(a:string)[h@'https://e/x.csv'])) | take 5";
        let mut m = DebuggerModel::new(src, 0);
        let Eligibility::NeedsApproval(original) = m.stages()[1].eligibility.clone() else {
            panic!("the externaldata stage needs approval");
        };
        m.start_what_if(1);
        assert_eq!(
            m.run_what_if(&[], now),
            Err(WhatIfError::NeedsApproval(original.clone()))
        );
        assert!(!m.is_busy(), "nothing is sent before the answer");
        m.set_what_if_candidate("where x in ((cluster('other').database('d').U | project a))");
        let Err(WhatIfError::NeedsApproval(candidate)) =
            m.run_what_if(std::slice::from_ref(&original), now)
        else {
            panic!("the candidate's own reason must be asked for");
        };
        assert_ne!(candidate, original);
        m.run_what_if(&[original, candidate], now).unwrap();
        assert!(m.is_busy());
    }

    #[test]
    fn a_lost_request_is_a_failure_not_a_cancel() {
        let mut m = DebuggerModel::new(SPEC, 0);
        m.run_selected(false);
        let d = m.next_dispatch(now).unwrap();
        m.on_outcome(
            d.generation,
            RequestOutcome {
                end: Ending::Lost,
                ..Default::default()
            },
        );
        assert_eq!(
            m.result(0).map(|r| r.state.clone()),
            Some(RunState::Failed(Failure::Lost))
        );
        assert_eq!(m.row_status(0), RowStatus::Failed);
    }
}
