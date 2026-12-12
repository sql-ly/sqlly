//! What-if stage diff state: a candidate text for one stage, the paired
//! original / candidate requests (same frozen time and options), both
//! answers, and the comparison drawn from them. Apply re-validates against
//! the current editor text before returning the new script; Discard is
//! just dropping the session. Pure.

use sqlly_core::{CellValue, ResultColumn};
use sqlly_lang::kql::debug_plan::{
    ApprovalReason, ColumnChange, CountObservation, DebugPlan, Provenance, Refusal, RequestMode,
    RequestOptions, diff_schema,
};
use sqlly_lang::kql::what_if::{
    CompareError, DEFAULT_DIFF_CAP, ForkError, RowDiff, compare_requests_approved, fork_stage,
    multiset_diff,
};

use super::model::{
    PREVIEW_ROWS, Phase, RequestOutcome, RunState, StageResult, cell_count, next_stamp,
};

/// How a null cell reads in the comparison's cell text. A marker no real
/// string cell can equal (it starts with NUL), so a null never compares
/// equal to the text `null`; the view shows it as the localized null word.
pub const NULL_CELL: &str = "\u{0}null";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Side {
    Original,
    Candidate,
}

/// Which request of a comparison is in flight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slot {
    pub side: Side,
    pub phase: Phase,
}

#[derive(Clone, Debug, PartialEq)]
pub enum WhatIfError {
    Fork(ForkError),
    Compare(CompareError),
    /// The original or the candidate stage reads something this run was not
    /// allowed to: each reason is asked for by name, so allowing one never
    /// covers another.
    NeedsApproval(ApprovalReason),
}

/// Why Apply refused.
#[derive(Clone, Debug, PartialEq)]
pub enum ApplyError {
    /// The stage no longer reads as it did when the change was tried.
    StageChanged,
    Fork(ForkError),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SideAnswer {
    pub state: Option<RunState>,
    pub columns: Vec<ResultColumn>,
    pub rows: Vec<Vec<CellValue>>,
    pub exact_count: Option<u64>,
}

impl SideAnswer {
    pub fn count(&self) -> Option<CountObservation> {
        let state = self.state.as_ref()?;
        Some(match (self.exact_count, state) {
            (Some(rows), _) => CountObservation {
                rows,
                provenance: Provenance::Exact,
            },
            (None, RunState::Ok) if (self.rows.len() as u64) < u64::from(PREVIEW_ROWS) => {
                CountObservation {
                    rows: self.rows.len() as u64,
                    provenance: Provenance::Exact,
                }
            }
            (None, s) if s.has_rows() => CountObservation {
                rows: self.rows.len() as u64,
                provenance: Provenance::PreviewLowerBound,
            },
            (None, _) => CountObservation {
                rows: 0,
                provenance: Provenance::Unavailable,
            },
        })
    }
}

/// Rows of both sides projected onto their shared columns, as display text.
#[derive(Clone, Debug, PartialEq)]
pub struct Comparison {
    pub columns: Vec<String>,
    pub diff: RowDiff<String>,
    /// Either side came back at its preview cap: the diff is of samples.
    pub sampled: bool,
}

pub struct WhatIfSession {
    stage: usize,
    original_stage_text: String,
    candidate: String,
    /// Prelude + statement when the comparison was built (staleness key).
    scope: Option<String>,
    requests: Vec<(Slot, String)>,
    original: SideAnswer,
    candidate_answer: SideAnswer,
    key_columns: Vec<String>,
    /// The diff of the two answers under `key_columns`, rebuilt only when
    /// an answer or the keys change (never per frame).
    comparison: Option<Comparison>,
    /// Changes whenever an answer, the keys or the requests change; keys
    /// what the view caches from this session.
    version: u64,
}

impl WhatIfSession {
    /// Start editing `stage`; the candidate starts as its current text.
    pub fn new(stage: usize, stage_text: &str) -> Self {
        Self {
            stage,
            original_stage_text: stage_text.to_string(),
            candidate: stage_text.to_string(),
            scope: None,
            requests: Vec::new(),
            original: SideAnswer::default(),
            candidate_answer: SideAnswer::default(),
            key_columns: Vec::new(),
            comparison: None,
            version: next_stamp(),
        }
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn stage(&self) -> usize {
        self.stage
    }

    pub fn candidate(&self) -> &str {
        &self.candidate
    }

    pub fn original_stage_text(&self) -> &str {
        &self.original_stage_text
    }

    pub fn set_candidate(&mut self, text: &str) {
        self.candidate = text.to_string();
    }

    pub fn requests(&self) -> &[(Slot, String)] {
        &self.requests
    }

    pub fn answer(&self, side: Side) -> &SideAnswer {
        match side {
            Side::Original => &self.original,
            Side::Candidate => &self.candidate_answer,
        }
    }

    pub fn has_answers(&self) -> bool {
        self.original.state.is_some() || self.candidate_answer.state.is_some()
    }

    /// Build the paired requests for the current candidate. Previews first
    /// (original, candidate), then counts when `count` is on. Returns the
    /// requests to send.
    ///
    /// `approved` lists the approval reasons the user allowed for this run:
    /// the original and the candidate stage are each checked against it, so
    /// allowing the original's `externaldata` never lets a candidate reach
    /// another cluster unasked.
    ///
    /// `reuse` is the stage's own current result under the same body and
    /// time anchor: it already is the original side's answer, so those
    /// requests are not sent again.
    pub fn prepare(
        &mut self,
        plan: &DebugPlan,
        src: &str,
        opts: &RequestOptions,
        count: bool,
        approved: &[ApprovalReason],
        reuse: Option<&StageResult>,
    ) -> Result<Vec<(Slot, String)>, WhatIfError> {
        self.original = SideAnswer::default();
        self.candidate_answer = SideAnswer::default();
        self.comparison = None;
        self.requests.clear();
        self.version = next_stamp();
        self.scope = Some(super::model::scope_key(plan, src));
        let built = (|| {
            let forked =
                fork_stage(src, plan, self.stage, &self.candidate).map_err(WhatIfError::Fork)?;
            let mut modes = vec![RequestMode::Preview { rows: PREVIEW_ROWS }];
            if count {
                modes.push(RequestMode::Count);
            }
            compare_requests_approved(src, plan, self.stage, &forked, &modes, opts, approved)
                .map_err(|e| match e {
                    CompareError::Original(Refusal::NeedsApproval(reason))
                    | CompareError::Candidate(Refusal::NeedsApproval(reason)) => {
                        WhatIfError::NeedsApproval(reason)
                    }
                    other => WhatIfError::Compare(other),
                })
        })();
        let pairs = built?;
        for pair in pairs {
            let phase = match pair.mode {
                RequestMode::Count => Phase::Count,
                _ => Phase::Preview,
            };
            self.requests.push((
                Slot {
                    side: Side::Original,
                    phase,
                },
                pair.original,
            ));
            self.requests.push((
                Slot {
                    side: Side::Candidate,
                    phase,
                },
                pair.candidate,
            ));
        }
        let mut send = self.requests.clone();
        if let Some(result) = reuse.filter(|r| r.state == RunState::Ok) {
            self.original = SideAnswer {
                state: Some(RunState::Ok),
                columns: result.columns.clone(),
                rows: result.rows.clone(),
                exact_count: result.exact_count,
            };
            // The count is still asked for when the kept result has none
            // and its preview hit the row cap.
            let count_known = result.exact_count.is_some() || result.preview_complete();
            send.retain(|(slot, _)| {
                slot.side != Side::Original || (slot.phase == Phase::Count && !count_known)
            });
        }
        Ok(send)
    }

    pub fn on_outcome(&mut self, slot: Slot, state: RunState, outcome: RequestOutcome) {
        let side = match slot.side {
            Side::Original => &mut self.original,
            Side::Candidate => &mut self.candidate_answer,
        };
        match slot.phase {
            Phase::Preview => {
                side.state = Some(state);
                side.columns = outcome.columns;
                side.rows = outcome.rows;
            }
            Phase::Count => {
                if state == RunState::Ok {
                    side.exact_count = outcome
                        .rows
                        .first()
                        .and_then(|r| r.first())
                        .and_then(cell_count);
                }
            }
        }
        self.version = next_stamp();
        self.comparison = self.compare();
    }

    pub fn key_columns(&self) -> &[String] {
        &self.key_columns
    }

    pub fn set_key_columns(&mut self, keys: Vec<String>) {
        self.key_columns = keys;
        self.version = next_stamp();
        self.comparison = self.compare();
    }

    /// Columns added, removed or retyped by the candidate.
    pub fn schema_diff(&self) -> Option<Vec<ColumnChange>> {
        let (a, b) = (&self.original, &self.candidate_answer);
        if !a.state.as_ref()?.has_rows() || !b.state.as_ref()?.has_rows() {
            return None;
        }
        let schema = |s: &SideAnswer| -> Vec<(String, String)> {
            s.columns
                .iter()
                .map(|c| (c.name.clone(), c.data_type.clone()))
                .collect()
        };
        Some(diff_schema(&schema(a), &schema(b)))
    }

    /// Columns present on both sides (original order): the diff's columns
    /// and the key choices.
    pub fn shared_columns(&self) -> Vec<String> {
        self.original
            .columns
            .iter()
            .filter(|c| {
                self.candidate_answer
                    .columns
                    .iter()
                    .any(|d| d.name == c.name)
            })
            .map(|c| c.name.clone())
            .collect()
    }

    /// Row-multiset difference of the two samples over the shared columns,
    /// matched by the chosen key columns when any.
    pub fn comparison(&self) -> Option<&Comparison> {
        self.comparison.as_ref()
    }

    fn compare(&self) -> Option<Comparison> {
        let (a, b) = (&self.original, &self.candidate_answer);
        if !a.state.as_ref()?.has_rows() || !b.state.as_ref()?.has_rows() {
            return None;
        }
        let columns = self.shared_columns();
        let project = |s: &SideAnswer| -> Vec<Vec<String>> {
            let idx: Vec<usize> = columns
                .iter()
                .filter_map(|n| s.columns.iter().position(|c| &c.name == n))
                .collect();
            s.rows
                .iter()
                .map(|r| idx.iter().map(|&i| cell_text(r.get(i))).collect())
                .collect()
        };
        let keys: Vec<usize> = self
            .key_columns
            .iter()
            .filter_map(|k| columns.iter().position(|c| c == k))
            .collect();
        let diff = multiset_diff(
            &project(a),
            &project(b),
            (!keys.is_empty()).then_some(keys.as_slice()),
            DEFAULT_DIFF_CAP,
        );
        let cap = PREVIEW_ROWS as usize;
        Some(Comparison {
            columns,
            diff,
            sampled: a.rows.len() >= cap || b.rows.len() >= cap,
        })
    }

    /// The new editor text with the candidate applied, re-validated against
    /// `src` / `plan` as they are now.
    pub fn apply(&self, plan: &DebugPlan, src: &str) -> Result<String, ApplyError> {
        let stage = plan
            .stages
            .get(self.stage)
            .ok_or(ApplyError::StageChanged)?;
        if src.get(stage.start..stage.end) != Some(self.original_stage_text.as_str()) {
            return Err(ApplyError::StageChanged);
        }
        fork_stage(src, plan, self.stage, &self.candidate).map_err(ApplyError::Fork)
    }

    /// The prelude or statement (`scope_key`) changed since the comparison
    /// ran.
    pub fn is_stale(&self, scope: &str) -> bool {
        self.scope.as_deref().is_some_and(|s| s != scope)
    }
}

fn cell_text(cell: Option<&CellValue>) -> String {
    match cell {
        None | Some(CellValue::Null) => NULL_CELL.into(),
        Some(CellValue::Bool(b)) => b.to_string(),
        Some(CellValue::I64(n)) => n.to_string(),
        Some(CellValue::F64(f)) => f.to_string(),
        Some(CellValue::String(s)) => s.clone(),
        Some(CellValue::Bytes(b)) => format!("0x{}", hex(b)),
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_lang::kql::debug_plan::plan_debug;

    const SRC: &str = "Events\n| where Timestamp > ago(7d)\n| where Severity == \"Error\"\n| summarize count() by Service";

    fn opts() -> RequestOptions {
        RequestOptions {
            query_now: Some("2026-12-08T09:00:00Z".into()),
            server_timeout_secs: Some(30),
            approved: false,
        }
    }

    fn rows(values: &[(&str, &str)]) -> RequestOutcome {
        RequestOutcome {
            columns: vec![
                ResultColumn {
                    name: "Service".into(),
                    data_type: "string".into(),
                    nullable: true,
                },
                ResultColumn {
                    name: "Severity".into(),
                    data_type: "string".into(),
                    nullable: true,
                },
            ],
            rows: values
                .iter()
                .map(|(a, b)| {
                    vec![
                        CellValue::String((*a).into()),
                        CellValue::String((*b).into()),
                    ]
                })
                .collect(),
            ..Default::default()
        }
    }

    fn run(s: &mut WhatIfSession, plan: &DebugPlan, count: bool) -> Vec<(Slot, String)> {
        s.prepare(plan, SRC, &opts(), count, &[], None).unwrap()
    }

    #[test]
    fn pairs_share_options_and_the_diff_is_a_multiset() {
        let plan = plan_debug(SRC, 0);
        let mut s = WhatIfSession::new(2, "where Severity == \"Error\"");
        s.set_candidate("where Severity =~ \"error\"");
        let reqs = run(&mut s, &plan, true);
        assert_eq!(reqs.len(), 4);
        for (_, r) in &reqs {
            assert!(r.starts_with("set query_now = datetime(2026-12-08T09:00:00Z);"));
        }
        assert!(reqs[0].1.contains("== \"Error\""));
        assert!(reqs[1].1.contains("=~ \"error\""));
        assert_eq!(reqs[2].0.phase, Phase::Count);
        let preview = |side| Slot {
            side,
            phase: Phase::Preview,
        };
        s.on_outcome(
            preview(Side::Original),
            RunState::Ok,
            rows(&[("auth", "Error"), ("search", "Error")]),
        );
        s.on_outcome(
            preview(Side::Candidate),
            RunState::Ok,
            rows(&[("auth", "Error"), ("search", "Error"), ("auth", "error")]),
        );
        s.on_outcome(
            Slot {
                side: Side::Candidate,
                phase: Phase::Count,
            },
            RunState::Ok,
            RequestOutcome {
                rows: vec![vec![CellValue::I64(3)]],
                ..Default::default()
            },
        );
        let a = s.answer(Side::Original).count().unwrap();
        assert_eq!((a.rows, a.provenance), (2, Provenance::Exact));
        let b = s.answer(Side::Candidate).count().unwrap();
        assert_eq!((b.rows, b.provenance), (3, Provenance::Exact));
        assert_eq!(s.schema_diff().unwrap().len(), 2, "two unchanged columns");
        let c = s.comparison().unwrap();
        assert_eq!(c.diff.added_count, 1);
        assert_eq!(c.diff.removed_count, 0);
        assert_eq!(c.diff.added[0], vec!["auth".to_string(), "error".into()]);
        assert!(!c.sampled);
        // Keyed by Service: the extra auth row pairs as changed.
        s.set_key_columns(vec!["Service".into()]);
        let c = s.comparison().unwrap();
        assert_eq!(c.diff.added_count + c.diff.changed_count, 1);
    }

    #[test]
    fn invalid_candidates_build_nothing() {
        let plan = plan_debug(SRC, 0);
        let mut s = WhatIfSession::new(2, "where Severity == \"Error\"");
        s.set_candidate("where a > 1 | take 5");
        assert!(matches!(
            s.prepare(&plan, SRC, &opts(), false, &[], None),
            Err(WhatIfError::Fork(ForkError::MultipleStages))
        ));
        assert!(s.requests().is_empty());
        s.set_candidate("   ");
        assert!(matches!(
            s.prepare(&plan, SRC, &opts(), false, &[], None),
            Err(WhatIfError::Fork(ForkError::Empty))
        ));
        s.set_candidate(".drop table T");
        assert!(s.prepare(&plan, SRC, &opts(), false, &[], None).is_err());
    }

    #[test]
    fn apply_replaces_only_the_stage_and_discard_touches_nothing() {
        let plan = plan_debug(SRC, 0);
        let mut s = WhatIfSession::new(2, "where Severity == \"Error\"");
        s.set_candidate("where Severity =~ \"error\"");
        let applied = s.apply(&plan, SRC).unwrap();
        assert_eq!(applied, SRC.replace("== \"Error\"", "=~ \"error\""));
        // Discard = drop the session: the source is whatever it was.
        drop(s);
        assert!(SRC.contains("== \"Error\""));
    }

    #[test]
    fn apply_refuses_when_the_stage_changed_and_staleness_is_tracked() {
        let plan = plan_debug(SRC, 0);
        let mut s = WhatIfSession::new(2, "where Severity == \"Error\"");
        s.set_candidate("where Severity =~ \"error\"");
        run(&mut s, &plan, false);
        let scope = |text: &str| crate::kql_debugger::model::scope_key(&plan_debug(text, 0), text);
        assert!(!s.is_stale(&scope(SRC)));
        let edited = SRC.replace("== \"Error\"", "== \"Warning\"");
        assert!(s.is_stale(&scope(&edited)));
        // Text outside the debugged statement does not make it stale.
        let other = format!("{SRC};\nOther | take 1");
        assert!(!s.is_stale(&scope(&other)));
        let edited_plan = plan_debug(&edited, 0);
        assert_eq!(
            s.apply(&edited_plan, &edited),
            Err(ApplyError::StageChanged)
        );
        // An edit elsewhere keeps Apply valid (re-validated against now).
        let elsewhere = SRC.replace("ago(7d)", "ago(1d)");
        let p = plan_debug(&elsewhere, 0);
        assert!(s.is_stale(&scope(&elsewhere)));
        assert_eq!(
            s.apply(&p, &elsewhere).unwrap(),
            elsewhere.replace("== \"Error\"", "=~ \"error\"")
        );
        // A removed stage.
        let short = "Events\n| where Timestamp > ago(7d)";
        assert_eq!(
            s.apply(&plan_debug(short, 0), short),
            Err(ApplyError::StageChanged)
        );
    }

    #[test]
    fn capped_samples_are_flagged() {
        let plan = plan_debug(SRC, 0);
        let mut s = WhatIfSession::new(1, "where Timestamp > ago(7d)");
        s.set_candidate("where Timestamp > ago(1d)");
        run(&mut s, &plan, false);
        let big: Vec<(String, String)> = (0..PREVIEW_ROWS)
            .map(|i| (format!("s{i}"), "Info".to_string()))
            .collect();
        let refs: Vec<(&str, &str)> = big.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
        let full = rows(&refs);
        let preview = |side| Slot {
            side,
            phase: Phase::Preview,
        };
        s.on_outcome(preview(Side::Original), RunState::Ok, full.clone());
        s.on_outcome(preview(Side::Candidate), RunState::Ok, rows(&refs[..3]));
        let a = s.answer(Side::Original).count().unwrap();
        assert_eq!(a.provenance, Provenance::PreviewLowerBound);
        assert!(s.comparison().unwrap().sampled);
    }
}
