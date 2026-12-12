//! Lost Row Detective state: one key followed through the stages of the
//! debugged statement. The probes come from `sqlly_lang::kql::lost_row`
//! (same refusal / approval / options rules as stage requests); this file
//! only tracks which ran, what each found and the evidence for the first
//! stage where the key is gone. Pure: no gpui, no I/O.

use sqlly_core::{CellValue, ResultColumn};
use sqlly_intel::kql::KqlType;
use sqlly_lang::kql::debug_plan::{ApprovalReason, DebugPlan, Refusal, RequestOptions};
use sqlly_lang::kql::json_path::Literal;
use sqlly_lang::kql::lost_row::{
    AmbiguityReason, FilterVerdict, KeyProbeMode, KeySpec, LostRowPlan, NotApplicableReason,
    StageProbeStatus, explain_filter_failure, filter_predicate, plan_lost_row,
};

use super::model::{Failure, RequestOutcome, RunState};

/// Why a stage has no Present / Gone answer.
#[derive(Clone, Debug, PartialEq)]
pub enum NotChecked {
    /// Its probe has not run (yet, or the run stopped before it).
    NotRun,
    /// A stage after the first Gone one: the question is already answered.
    AfterGone,
    Refused(Refusal),
    NeedsApproval(ApprovalReason),
    /// `render`: presentation only.
    Presentation,
    /// `consume`: returns no rows.
    NoOutput,
    Failed(Failure),
    Canceled,
}

/// The presence column of one stage row.
#[derive(Clone, Debug, PartialEq)]
pub enum Presence {
    Present,
    Gone,
    Ambiguous(AmbiguityReason),
    NotChecked(NotChecked),
}

/// The word family of a [`Presence`], for the glyph and the short label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresenceKind {
    Present,
    Gone,
    Ambiguous,
    NotChecked,
}

impl Presence {
    pub fn kind(&self) -> PresenceKind {
        match self {
            Presence::Present => PresenceKind::Present,
            Presence::Gone => PresenceKind::Gone,
            Presence::Ambiguous(_) => PresenceKind::Ambiguous,
            Presence::NotChecked(_) => PresenceKind::NotChecked,
        }
    }
}

/// The first row a `take 1` probe returned, kept for the evidence.
#[derive(Clone, Debug, PartialEq)]
pub struct ProbeRow {
    pub columns: Vec<ResultColumn>,
    pub row: Vec<CellValue>,
}

/// What explains the first Gone stage.
#[derive(Clone, Debug, PartialEq)]
pub enum Evidence {
    /// The key is not in the source at all.
    NotInSource,
    /// A `where` filter, evaluated against the row seen at `last_present`.
    Filter {
        predicate: String,
        last_present: usize,
        verdict: FilterVerdict,
    },
    /// A `where` filter with no Present row before it to evaluate.
    FilterWithoutRow { predicate: String },
    /// `join` / `lookup`: the key found no partner on the other side.
    Join { stage_text: String },
    /// Any other operator: its text is the evidence.
    Operator { stage_text: String },
}

/// How many probes one press sends at most (the debugger's Run all cap).
pub const PROBES_PER_RUN: usize = super::model::MAX_AUTO_STAGES;

pub struct LostRowSession {
    key: KeySpec,
    plan: LostRowPlan,
    approved: bool,
    presence: Vec<Presence>,
    rows: Vec<Option<ProbeRow>>,
    /// Prelude + statement the probes were planned against (staleness key).
    scope: String,
    /// Changes whenever an answer or an approval changes the session; keys
    /// what the view derives from it.
    stamp: u64,
}

impl LostRowSession {
    pub fn new(debug: &DebugPlan, src: &str, key: KeySpec, opts: &RequestOptions) -> Self {
        let plan = plan_lost_row(debug, src, &key, KeyProbeMode::TakeOne, opts);
        let mut session = Self {
            key,
            presence: Vec::new(),
            rows: vec![None; plan.stages.len()],
            approved: opts.approved,
            plan,
            scope: super::model::scope_key(debug, src),
            stamp: super::model::next_stamp(),
        };
        session.presence = session
            .plan
            .stages
            .iter()
            .map(|s| initial_presence(&s.status))
            .collect();
        session
    }

    pub fn key(&self) -> &KeySpec {
        &self.key
    }

    #[cfg(test)]
    pub fn plan_refusal(&self) -> Option<&Refusal> {
        self.plan.refusal.as_ref()
    }

    pub fn stamp(&self) -> u64 {
        self.stamp
    }

    /// The `scope_key` the probes were planned against.
    pub fn scope(&self) -> &str {
        &self.scope
    }

    pub fn presence(&self, stage: usize) -> Option<&Presence> {
        self.presence.get(stage)
    }

    pub fn probe_row(&self, stage: usize) -> Option<&ProbeRow> {
        self.rows.get(stage).and_then(Option::as_ref)
    }

    /// The probe request of `stage`, when it gets one.
    pub fn request(&self, stage: usize) -> Option<&str> {
        match &self.plan.stages.get(stage)?.status {
            StageProbeStatus::Probe { request, .. } => Some(request),
            _ => None,
        }
    }

    pub fn first_gone(&self) -> Option<usize> {
        self.presence.iter().position(|p| *p == Presence::Gone)
    }

    /// Checked so far / probes the plan holds.
    pub fn progress(&self) -> (usize, usize) {
        let total = self.plan.probe_count();
        let done = (0..self.presence.len())
            .filter(|&i| {
                self.request(i).is_some()
                    && matches!(self.presence[i], Presence::Present | Presence::Gone)
            })
            .count();
        (done, total)
    }

    /// Stages waiting for "Allow once".
    pub fn needs_approval(&self) -> bool {
        self.first_gone().is_none()
            && self
                .presence
                .iter()
                .any(|p| matches!(p, Presence::NotChecked(NotChecked::NeedsApproval(_))))
    }

    /// The next up-to-`max` probes to send: unrun probe stages in order,
    /// none once a stage is Gone.
    pub fn next_batch(&self, max: usize) -> Vec<(usize, String)> {
        if self.first_gone().is_some() {
            return Vec::new();
        }
        (0..self.presence.len())
            .filter(|&i| {
                matches!(
                    self.presence[i],
                    Presence::NotChecked(NotChecked::NotRun | NotChecked::Canceled)
                )
            })
            .filter_map(|i| self.request(i).map(|r| (i, r.to_string())))
            .take(max)
            .collect()
    }

    pub fn has_more(&self) -> bool {
        !self.next_batch(1).is_empty()
    }

    /// "Allow once" for this lost-row run: re-plan with approval, keeping
    /// every answer already found.
    pub fn approve(&mut self, debug: &DebugPlan, src: &str, opts: &RequestOptions) {
        let mut opts = opts.clone();
        opts.approved = true;
        let plan = plan_lost_row(debug, src, &self.key, KeyProbeMode::TakeOne, &opts);
        if plan.stages.len() != self.plan.stages.len() {
            return;
        }
        for (i, stage) in plan.stages.iter().enumerate() {
            if matches!(
                self.presence[i],
                Presence::NotChecked(NotChecked::NeedsApproval(_))
            ) {
                self.presence[i] = initial_presence(&stage.status);
            }
        }
        self.plan = plan;
        self.approved = true;
        self.stamp = super::model::next_stamp();
    }

    #[cfg(test)]
    pub fn approved(&self) -> bool {
        self.approved
    }

    /// Fold one probe's answer in. A Gone answer settles every later stage.
    pub fn on_outcome(&mut self, stage: usize, state: &RunState, outcome: &RequestOutcome) {
        if stage >= self.presence.len() {
            return;
        }
        self.stamp = super::model::next_stamp();
        self.presence[stage] = match state {
            RunState::Ok => {
                if outcome.rows.is_empty() {
                    Presence::Gone
                } else {
                    self.rows[stage] = Some(ProbeRow {
                        columns: outcome.columns.clone(),
                        row: outcome.rows[0].clone(),
                    });
                    Presence::Present
                }
            }
            // Rows before a server error still prove the key was there.
            RunState::Partial(_) if !outcome.rows.is_empty() => Presence::Present,
            RunState::Partial(message) => {
                Presence::NotChecked(NotChecked::Failed(Failure::Server(message.clone())))
            }
            RunState::Failed(f) => Presence::NotChecked(NotChecked::Failed(f.clone())),
            RunState::Canceled { .. } => Presence::NotChecked(NotChecked::Canceled),
        };
        if self.presence[stage] == Presence::Gone {
            for later in self.presence.iter_mut().skip(stage + 1) {
                if matches!(later, Presence::NotChecked(NotChecked::NotRun)) {
                    *later = Presence::NotChecked(NotChecked::AfterGone);
                }
            }
        }
    }

    /// The last stage before `stage` whose probe found the key.
    pub fn last_present_before(&self, stage: usize) -> Option<usize> {
        (0..stage.min(self.presence.len()))
            .rev()
            .find(|&i| self.presence[i] == Presence::Present && self.rows[i].is_some())
    }

    /// Why the key is gone at the first Gone stage.
    pub fn evidence(&self, debug: &DebugPlan, src: &str) -> Option<Evidence> {
        let gone = self.first_gone()?;
        if gone == 0 {
            return Some(Evidence::NotInSource);
        }
        let stage = debug.stages.get(gone)?;
        let stage_text = src.get(stage.start..stage.end).unwrap_or("").to_string();
        if let Some(predicate) = filter_predicate(debug, src, gone) {
            let Some(last) = self.last_present_before(gone) else {
                return Some(Evidence::FilterWithoutRow {
                    predicate: predicate.to_string(),
                });
            };
            let row = self.rows[last].as_ref()?;
            let named: Vec<(String, Option<Literal>)> = row
                .columns
                .iter()
                .zip(&row.row)
                .map(|(c, v)| (c.name.clone(), cell_to_literal(&c.data_type, v)))
                .collect();
            return Some(Evidence::Filter {
                predicate: predicate.to_string(),
                last_present: last,
                verdict: explain_filter_failure(predicate, &named),
            });
        }
        if matches!(stage.operator.as_str(), "join" | "lookup") {
            return Some(Evidence::Join { stage_text });
        }
        Some(Evidence::Operator { stage_text })
    }
}

fn initial_presence(status: &StageProbeStatus) -> Presence {
    match status {
        StageProbeStatus::Probe { .. } => Presence::NotChecked(NotChecked::NotRun),
        StageProbeStatus::Ambiguous(r) => Presence::Ambiguous(r.clone()),
        StageProbeStatus::NotApplicable(reason) => Presence::NotChecked(match reason {
            NotApplicableReason::Refused(Refusal::NeedsApproval(a)) => {
                NotChecked::NeedsApproval(a.clone())
            }
            NotApplicableReason::Refused(r) => NotChecked::Refused(r.clone()),
            NotApplicableReason::Presentation => NotChecked::Presentation,
            NotApplicableReason::NoOutput => NotChecked::NoOutput,
        }),
    }
}

/// A result cell as a typed literal for the filter explainer (`None` for
/// null). Kusto datetimes and other non-scalar types arrive as text.
pub fn cell_to_literal(kusto_type: &str, value: &CellValue) -> Option<Literal> {
    let text = match value {
        CellValue::Null | CellValue::Bytes(_) => return None,
        CellValue::Bool(b) => return Some(Literal::Bool(*b)),
        CellValue::I64(n) => match KqlType::parse(kusto_type) {
            KqlType::Real | KqlType::Decimal => return Some(Literal::Real(*n as f64)),
            _ => return Some(Literal::Long(*n)),
        },
        CellValue::F64(f) => match KqlType::parse(kusto_type) {
            KqlType::Long | KqlType::Int if f.fract() == 0.0 && f.is_finite() => {
                return Some(Literal::Long(*f as i64));
            }
            _ => return Some(Literal::Real(*f)),
        },
        CellValue::String(s) => s.as_str(),
    };
    typed_literal(kusto_type, text)
}

/// Text typed (or read) for a column of `kusto_type`, as a literal of that
/// type. `None` when it does not parse as one.
pub fn typed_literal(kusto_type: &str, text: &str) -> Option<Literal> {
    let t = text.trim();
    Some(match KqlType::parse(kusto_type) {
        KqlType::Long | KqlType::Int => Literal::Long(t.parse().ok()?),
        KqlType::Real | KqlType::Decimal => Literal::Real(t.parse().ok()?),
        KqlType::Bool => match t.to_ascii_lowercase().as_str() {
            "true" | "1" => Literal::Bool(true),
            "false" | "0" => Literal::Bool(false),
            _ => return None,
        },
        KqlType::DateTime if !t.is_empty() => Literal::DateTime(t.to_string()),
        KqlType::DateTime => return None,
        // Strings keep their exact text: case and spaces are the evidence.
        _ => Literal::String(text.to_string()),
    })
}

/// A literal shown back to the user (`"error"`, `42`, `datetime(…)`).
pub fn literal_display(l: &Literal) -> String {
    l.to_kql()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_lang::kql::debug_plan::plan_debug;
    use sqlly_lang::kql::lost_row::FailureReason;

    const SRC: &str = "Events\n| where Timestamp > ago(7d)\n| where Severity == \"Error\"\n| summarize count() by Service\n| top 10 by count_";

    fn opts(approved: bool) -> RequestOptions {
        RequestOptions {
            query_now: Some("2026-12-08T09:00:00Z".into()),
            server_timeout_secs: Some(30),
            approved,
        }
    }

    fn key(col: &str, v: &str) -> KeySpec {
        KeySpec {
            column: col.into(),
            value: Literal::String(v.into()),
        }
    }

    fn col(name: &str, ty: &str) -> ResultColumn {
        ResultColumn {
            name: name.into(),
            data_type: ty.into(),
            nullable: true,
        }
    }

    fn present(severity: &str) -> RequestOutcome {
        RequestOutcome {
            columns: vec![
                col("Timestamp", "datetime"),
                col("RequestId", "string"),
                col("Severity", "string"),
            ],
            rows: vec![vec![
                CellValue::String("2026-12-07T10:00:00Z".into()),
                CellValue::String("r-1042".into()),
                CellValue::String(severity.into()),
            ]],
            ..Default::default()
        }
    }

    #[test]
    fn probes_stop_at_the_first_gone_stage_and_explain_the_filter() {
        let plan = plan_debug(SRC, 0);
        let mut s = LostRowSession::new(&plan, SRC, key("RequestId", "r-1042"), &opts(false));
        // RequestId is grouped away by summarize: ambiguous, never probed.
        assert!(matches!(
            s.presence(3),
            Some(Presence::Ambiguous(AmbiguityReason::Aggregated))
        ));
        assert!(matches!(s.presence(4), Some(Presence::Ambiguous(_))));
        let batch = s.next_batch(PROBES_PER_RUN);
        assert_eq!(
            batch.iter().map(|(i, _)| *i).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        assert!(
            batch[2].1.contains("| where RequestId == 'r-1042'"),
            "{}",
            batch[2].1
        );
        assert!(batch[2].1.ends_with("| take 1"));
        assert!(batch[0].1.starts_with("set query_now"));
        s.on_outcome(0, &RunState::Ok, &present("error"));
        s.on_outcome(1, &RunState::Ok, &present("error"));
        s.on_outcome(2, &RunState::Ok, &RequestOutcome::default());
        assert_eq!(s.first_gone(), Some(2));
        assert!(s.next_batch(5).is_empty());
        assert!(!s.has_more());
        assert_eq!(s.progress(), (3, 3));
        let Some(Evidence::Filter {
            predicate,
            last_present,
            verdict,
        }) = s.evidence(&plan, SRC)
        else {
            panic!("filter evidence");
        };
        assert_eq!(predicate, "Severity == \"Error\"");
        assert_eq!(last_present, 1);
        assert!(matches!(
            verdict,
            FilterVerdict::Fails {
                reason: FailureReason::CaseMismatch { ref actual, .. },
                ..
            } if actual == "'error'"
        ));
    }

    #[test]
    fn a_gone_stage_settles_later_stages_and_gone_at_the_source_says_so() {
        let src = "Events | where a > 1 | where b > 2 | take 5";
        let plan = plan_debug(src, 0);
        let mut s = LostRowSession::new(&plan, src, key("Id", "x"), &opts(false));
        s.on_outcome(0, &RunState::Ok, &RequestOutcome::default());
        assert_eq!(s.evidence(&plan, src), Some(Evidence::NotInSource));
        assert_eq!(
            s.presence(2),
            Some(&Presence::NotChecked(NotChecked::AfterGone))
        );
    }

    #[test]
    fn null_fails_a_filter_and_non_filters_show_their_text() {
        let src = "T | where Level > 3 | join (U) on Id";
        let plan = plan_debug(src, 0);
        let mut s = LostRowSession::new(&plan, src, key("Id", "7"), &opts(false));
        let row = RequestOutcome {
            columns: vec![col("Id", "string"), col("Level", "long")],
            rows: vec![vec![CellValue::String("7".into()), CellValue::Null]],
            ..Default::default()
        };
        s.on_outcome(0, &RunState::Ok, &row);
        s.on_outcome(1, &RunState::Ok, &RequestOutcome::default());
        let Some(Evidence::Filter { verdict, .. }) = s.evidence(&plan, src) else {
            panic!("filter evidence");
        };
        assert!(matches!(
            verdict,
            FilterVerdict::Fails {
                reason: FailureReason::NullFailsComparison { .. },
                ..
            }
        ));
        // Same key, gone at the join instead.
        let mut s = LostRowSession::new(&plan, src, key("Id", "7"), &opts(false));
        s.on_outcome(0, &RunState::Ok, &row);
        s.on_outcome(1, &RunState::Ok, &row);
        s.on_outcome(2, &RunState::Ok, &RequestOutcome::default());
        assert!(matches!(
            s.evidence(&plan, src),
            Some(Evidence::Join { .. })
        ));
    }

    #[test]
    fn refused_stages_are_not_checked_and_never_sent() {
        let src = "T | where a > 1 | fork (take 1) (count) | project x";
        let plan = plan_debug(src, 0);
        let s = LostRowSession::new(&plan, src, key("a", "1"), &opts(false));
        assert!(matches!(
            s.presence(2),
            Some(Presence::NotChecked(NotChecked::Refused(_)))
        ));
        assert!(s.request(2).is_none());
        assert_eq!(
            s.next_batch(9).iter().map(|(i, _)| *i).collect::<Vec<_>>(),
            vec![0, 1]
        );
        // A management command refuses the whole session.
        let plan = plan_debug(".show tables", 0);
        let s = LostRowSession::new(&plan, ".show tables", key("a", "1"), &opts(false));
        assert!(s.plan_refusal().is_some());
        assert!(s.next_batch(5).is_empty());
    }

    #[test]
    fn approval_is_asked_once_per_run_and_keeps_answers() {
        let src = "cluster('other').database('db').T | where x == 1";
        let plan = plan_debug(src, 0);
        let mut s = LostRowSession::new(&plan, src, key("Id", "a"), &opts(false));
        assert!(s.needs_approval());
        assert!(s.next_batch(5).is_empty(), "nothing sent without consent");
        s.approve(&plan, src, &opts(false));
        assert!(s.approved());
        assert!(!s.needs_approval());
        let batch = s.next_batch(5);
        assert_eq!(batch.len(), 2);
        s.on_outcome(0, &RunState::Ok, &present("x"));
        // A new session (a new run) asks again.
        let fresh = LostRowSession::new(&plan, src, key("Id", "a"), &opts(false));
        assert!(fresh.needs_approval());
        assert_eq!(s.presence(0), Some(&Presence::Present));
    }

    #[test]
    fn failures_and_cancels_are_not_checked_and_can_be_retried() {
        let plan = plan_debug(SRC, 0);
        let mut s = LostRowSession::new(&plan, SRC, key("RequestId", "r"), &opts(false));
        s.on_outcome(
            0,
            &RunState::Failed(Failure::Server("'RequestId' unknown".into())),
            &RequestOutcome::default(),
        );
        assert!(matches!(
            s.presence(0),
            Some(Presence::NotChecked(NotChecked::Failed(_)))
        ));
        s.on_outcome(
            1,
            &RunState::Canceled { confirmed: true },
            &RequestOutcome::default(),
        );
        // Canceled probes are offered again; failed ones are not.
        assert_eq!(
            s.next_batch(5).iter().map(|(i, _)| *i).collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[test]
    fn batches_are_capped() {
        let src = format!("T{}", "\n| where x > 1".repeat(8));
        let plan = plan_debug(&src, 0);
        let s = LostRowSession::new(&plan, &src, key("x", "2"), &opts(false));
        assert_eq!(s.next_batch(PROBES_PER_RUN).len(), PROBES_PER_RUN);
        assert_eq!(s.progress(), (0, 9));
    }

    #[test]
    fn typed_literals_follow_the_column_type() {
        assert_eq!(typed_literal("long", " 42 "), Some(Literal::Long(42)));
        assert_eq!(typed_literal("long", "x"), None);
        assert_eq!(typed_literal("bool", "True"), Some(Literal::Bool(true)));
        assert_eq!(
            typed_literal("string", " Error "),
            Some(Literal::String(" Error ".into()))
        );
        assert_eq!(
            cell_to_literal("real", &CellValue::I64(3)),
            Some(Literal::Real(3.0))
        );
        assert_eq!(cell_to_literal("string", &CellValue::Null), None);
        assert_eq!(literal_display(&Literal::String("a".into())), "'a'");
    }
}
