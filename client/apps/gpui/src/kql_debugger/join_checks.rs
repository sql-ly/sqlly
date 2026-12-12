//! Join Detective state for one `join` / `lookup` stage: the parsed spec,
//! the bounded probe set from `sqlly_lang::kql::join_detective`, what each
//! probe returned, and the findings mapped from those results. Pure.

use sqlly_core::{CellValue, ResultColumn};
use sqlly_lang::kql::debug_plan::{
    ApprovalReason, CountObservation, DebugPlan, Provenance, Refusal, RequestOptions,
};
use sqlly_lang::kql::join_detective::{
    JoinFixCandidate, JoinMultiplication, JoinParseError, JoinProbe, JoinProbeKind, JoinSide,
    JoinSpec, candidate_fixes, join_probes, multiplication, parse_join,
};

use super::model::{RequestOutcome, RunState, cell_count, next_stamp};

/// One probe's answer.
#[derive(Clone, Debug, PartialEq)]
pub struct ProbeAnswer {
    pub state: RunState,
    pub columns: Vec<ResultColumn>,
    pub rows: Vec<Vec<CellValue>>,
    /// Unique per stored answer; keys the grid the view builds from it.
    pub stamp: u64,
}

/// Rows of one side whose key is null or empty, out of all its rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NullOrEmpty {
    pub rows: u64,
    pub null_or_empty: u64,
}

/// What the finished probes say, side by side (`[left, right]`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct JoinFindings {
    pub left_rows: Option<u64>,
    pub right_rows: Option<u64>,
    pub joined_rows: Option<u64>,
    /// Only from three exact counts.
    pub multiplication: Option<JoinMultiplication>,
    pub null_or_empty: [Option<NullOrEmpty>; 2],
    /// Number of lower-cased keys with more than one spelling (first 20).
    pub case_variant_keys: [Option<usize>; 2],
}

pub struct JoinSession {
    spec: Result<JoinSpec, JoinParseError>,
    probes: Vec<JoinProbe>,
    answers: Vec<Option<ProbeAnswer>>,
    fixes: Vec<JoinFixCandidate>,
    approved: bool,
    /// Prelude + statement the probes were built from (staleness key).
    scope: String,
    /// Changes whenever the session's content does (a new answer, an
    /// approval); keys what the view derives from the session.
    stamp: u64,
}

pub fn side_index(side: JoinSide) -> usize {
    match side {
        JoinSide::Left => 0,
        JoinSide::Right => 1,
    }
}

impl JoinSession {
    pub fn new(plan: &DebugPlan, src: &str, stage: usize, opts: &RequestOptions) -> Self {
        let spec = parse_join(plan, src, stage);
        let (probes, fixes) = match &spec {
            Ok(spec) => (
                join_probes(plan, src, spec, opts),
                candidate_fixes(plan, src, spec, None),
            ),
            Err(_) => (Vec::new(), Vec::new()),
        };
        Self {
            answers: vec![None; probes.len()],
            spec,
            probes,
            fixes,
            approved: opts.approved,
            scope: super::model::scope_key(plan, src),
            stamp: next_stamp(),
        }
    }

    pub fn stamp(&self) -> u64 {
        self.stamp
    }

    /// The `scope_key` the probes were built against.
    pub fn scope(&self) -> &str {
        &self.scope
    }

    pub fn spec(&self) -> Result<&JoinSpec, &JoinParseError> {
        self.spec.as_ref()
    }

    pub fn probes(&self) -> &[JoinProbe] {
        &self.probes
    }

    pub fn answer(&self, index: usize) -> Option<&ProbeAnswer> {
        self.answers.get(index).and_then(Option::as_ref)
    }

    pub fn answer_of(&self, kind: JoinProbeKind) -> Option<&ProbeAnswer> {
        let i = self.probes.iter().position(|p| p.kind == kind)?;
        self.answer(i)
    }

    pub fn fixes(&self) -> &[JoinFixCandidate] {
        &self.fixes
    }

    #[cfg(test)]
    pub fn approved(&self) -> bool {
        self.approved
    }

    /// Requests "Run join checks" sends now.
    pub fn request_count(&self) -> usize {
        self.probes.iter().filter(|p| p.request.is_ok()).count()
    }

    /// The approval the probe set waits for, if any.
    pub fn needs_approval(&self) -> Option<&ApprovalReason> {
        self.probes.iter().find_map(|p| match &p.request {
            Err(Refusal::NeedsApproval(a)) => Some(a),
            _ => None,
        })
    }

    /// A refusal that is not an approval question (multi-output, plugin).
    pub fn refusal(&self) -> Option<&Refusal> {
        self.probes.iter().find_map(|p| match &p.request {
            Err(Refusal::NeedsApproval(_)) | Ok(_) => None,
            Err(r) => Some(r),
        })
    }

    pub fn has_answers(&self) -> bool {
        self.answers.iter().any(Option::is_some)
    }

    /// Probes to send: every buildable one not answered yet, in order.
    pub fn pending(&self) -> Vec<(usize, JoinProbeKind, String)> {
        self.probes
            .iter()
            .enumerate()
            .filter(|(i, _)| self.answers[*i].is_none())
            .filter_map(|(i, p)| p.request.as_ref().ok().map(|r| (i, p.kind, r.clone())))
            .collect()
    }

    /// "Allow once": rebuild the probe set approved for this check run.
    pub fn approve(&mut self, plan: &DebugPlan, src: &str, opts: &RequestOptions) {
        let mut opts = opts.clone();
        opts.approved = true;
        if let Ok(spec) = &self.spec {
            let probes = join_probes(plan, src, spec, &opts);
            if probes.len() == self.probes.len() {
                self.probes = probes;
                self.approved = true;
                self.stamp = next_stamp();
            }
        }
    }

    /// Clear answers for a fresh run.
    #[cfg(test)]
    pub fn reset_answers(&mut self) {
        self.answers = vec![None; self.probes.len()];
    }

    pub fn on_outcome(&mut self, index: usize, state: RunState, outcome: RequestOutcome) {
        if let Some(slot) = self.answers.get_mut(index) {
            let stamp = next_stamp();
            *slot = Some(ProbeAnswer {
                state,
                columns: outcome.columns,
                rows: outcome.rows,
                stamp,
            });
            self.stamp = stamp;
        }
    }

    /// Answer the exact row count probe `kind` from a count already known
    /// (the stage list holds it), so the check run does not buy it again.
    pub fn answer_known_count(&mut self, kind: JoinProbeKind, rows: u64) {
        let Some(index) = self
            .probes
            .iter()
            .position(|p| p.kind == kind && p.request.is_ok())
        else {
            return;
        };
        let Ok(rows) = i64::try_from(rows) else {
            return;
        };
        self.on_outcome(
            index,
            RunState::Ok,
            RequestOutcome {
                rows: vec![vec![CellValue::I64(rows)]],
                ..Default::default()
            },
        );
    }

    fn count_of(&self, kind: JoinProbeKind) -> Option<u64> {
        let a = self.answer_of(kind).filter(|a| a.state == RunState::Ok)?;
        a.rows.first()?.first().and_then(cell_count)
    }

    /// The exact joined row count, once that check answered.
    pub fn joined_rows(&self) -> Option<u64> {
        self.count_of(JoinProbeKind::JoinedRowCount)
    }

    pub fn findings(&self) -> JoinFindings {
        let left_rows = self.count_of(JoinProbeKind::RowCount(JoinSide::Left));
        let right_rows = self.count_of(JoinProbeKind::RowCount(JoinSide::Right));
        let joined_rows = self.count_of(JoinProbeKind::JoinedRowCount);
        let exact = |rows: u64| CountObservation {
            rows,
            provenance: Provenance::Exact,
        };
        let multiplication = match (left_rows, right_rows, joined_rows) {
            (Some(l), Some(r), Some(j)) => Some(multiplication(exact(l), exact(r), exact(j))),
            _ => None,
        };
        let mut out = JoinFindings {
            left_rows,
            right_rows,
            joined_rows,
            multiplication,
            ..Default::default()
        };
        for side in [JoinSide::Left, JoinSide::Right] {
            let i = side_index(side);
            out.null_or_empty[i] = self
                .answer_of(JoinProbeKind::NullOrEmptyKeys(side))
                .filter(|a| a.state == RunState::Ok)
                .and_then(|a| {
                    let row = a.rows.first()?;
                    let at = |name: &str| {
                        let c = a.columns.iter().position(|c| c.name == name)?;
                        row.get(c).and_then(cell_count)
                    };
                    Some(NullOrEmpty {
                        rows: at("Rows")?,
                        null_or_empty: at("NullOrEmptyKeys")?,
                    })
                });
            out.case_variant_keys[i] = self
                .answer_of(JoinProbeKind::CaseVariants(side))
                .filter(|a| a.state == RunState::Ok)
                .map(|a| a.rows.len());
        }
        out
    }
}

/// Requests the probe set would send when nothing refuses (for the
/// button label before the panel builds a session).
#[cfg(test)]
pub const PROBE_SET_SIZE: usize = 11;

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_lang::kql::debug_plan::plan_debug;
    use sqlly_lang::kql::join_detective::{JoinFix, JoinKind};

    const SRC: &str = "Orders\n| where Day > ago(1d)\n| join (Customers | where Active) on CustomerId\n| project Name";

    fn opts() -> RequestOptions {
        RequestOptions {
            query_now: Some("2026-12-08T09:00:00Z".into()),
            server_timeout_secs: Some(30),
            approved: false,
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

    fn answer_all(s: &mut JoinSession, counts: [i64; 3]) {
        for (i, kind, _) in s.pending() {
            let outcome = match kind {
                JoinProbeKind::RowCount(JoinSide::Left) => count(counts[0]),
                JoinProbeKind::RowCount(JoinSide::Right) => count(counts[1]),
                JoinProbeKind::JoinedRowCount => count(counts[2]),
                JoinProbeKind::NullOrEmptyKeys(_) => RequestOutcome {
                    columns: vec![
                        ResultColumn {
                            name: "Rows".into(),
                            data_type: "long".into(),
                            nullable: false,
                        },
                        ResultColumn {
                            name: "NullOrEmptyKeys".into(),
                            data_type: "long".into(),
                            nullable: false,
                        },
                    ],
                    rows: vec![vec![CellValue::I64(1000), CellValue::I64(12)]],
                    ..Default::default()
                },
                JoinProbeKind::CaseVariants(JoinSide::Right) => RequestOutcome {
                    rows: vec![
                        vec![CellValue::String("c-1".into()), CellValue::I64(2)],
                        vec![CellValue::String("c-9".into()), CellValue::I64(3)],
                    ],
                    ..Default::default()
                },
                _ => RequestOutcome::default(),
            };
            s.on_outcome(i, RunState::Ok, outcome);
        }
    }

    #[test]
    fn eleven_bounded_probes_map_to_findings() {
        let plan = plan_debug(SRC, 0);
        let mut s = JoinSession::new(&plan, SRC, 2, &opts());
        let spec = s.spec().unwrap();
        assert_eq!(spec.effective_kind, JoinKind::InnerUnique);
        assert!(spec.uses_default_kind());
        assert_eq!(s.request_count(), PROBE_SET_SIZE);
        assert!(s.needs_approval().is_none() && s.refusal().is_none());
        assert!(
            s.pending()
                .iter()
                .all(|(_, _, r)| r.starts_with("set query_now"))
        );
        assert!(!s.has_answers());
        answer_all(&mut s, [1000, 240, 1380]);
        assert!(s.pending().is_empty());
        let f = s.findings();
        assert_eq!(
            (f.left_rows, f.right_rows, f.joined_rows),
            (Some(1000), Some(240), Some(1380))
        );
        assert!(matches!(
            f.multiplication,
            Some(JoinMultiplication::Exact {
                multiplied: true,
                ..
            })
        ));
        assert_eq!(
            f.null_or_empty[0],
            Some(NullOrEmpty {
                rows: 1000,
                null_or_empty: 12
            })
        );
        assert_eq!(f.case_variant_keys, [Some(0), Some(2)]);
        // Fixes are previews: explicit innerunique keeps results, the rest change them.
        let fixes = s.fixes();
        assert!(
            fixes
                .iter()
                .any(|c| c.fix == JoinFix::ExplicitKind(JoinKind::InnerUnique)
                    && !c.changes_semantics)
        );
        assert!(
            fixes
                .iter()
                .any(|c| c.fix == JoinFix::LowercaseKeys && c.changes_semantics)
        );
        assert!(fixes.iter().all(|c| !c.statement.is_empty()));
    }

    #[test]
    fn multiplication_needs_every_count() {
        let plan = plan_debug(SRC, 0);
        let mut s = JoinSession::new(&plan, SRC, 2, &opts());
        let joined = s
            .probes()
            .iter()
            .position(|p| p.kind == JoinProbeKind::JoinedRowCount)
            .unwrap();
        s.on_outcome(joined, RunState::Ok, count(10));
        let failed = s
            .probes()
            .iter()
            .position(|p| p.kind == JoinProbeKind::RowCount(JoinSide::Left))
            .unwrap();
        s.on_outcome(
            failed,
            RunState::Failed(super::super::model::Failure::Server("boom".into())),
            RequestOutcome::default(),
        );
        let f = s.findings();
        assert_eq!(f.joined_rows, Some(10));
        assert_eq!(f.left_rows, None);
        assert_eq!(f.multiplication, None, "never claimed from partial counts");
        s.reset_answers();
        assert!(!s.has_answers());
    }

    #[test]
    fn cross_cluster_right_side_waits_for_approval() {
        let src = "T | join (cluster('other').database('d').U) on Id";
        let plan = plan_debug(src, 0);
        let mut s = JoinSession::new(&plan, src, 1, &opts());
        assert_eq!(s.needs_approval(), Some(&ApprovalReason::CrossCluster));
        let before = s.request_count();
        assert!(before < PROBE_SET_SIZE, "right-side probes wait");
        s.approve(&plan, src, &opts());
        assert!(s.approved());
        assert_eq!(s.request_count(), PROBE_SET_SIZE);
        assert!(s.needs_approval().is_none());
    }

    #[test]
    fn non_join_stage_has_no_probes() {
        let plan = plan_debug(SRC, 0);
        let s = JoinSession::new(&plan, SRC, 1, &opts());
        assert!(s.spec().is_err());
        assert_eq!(s.request_count(), 0);
        assert!(s.pending().is_empty());
    }
}
