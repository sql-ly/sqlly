//! Statements that take longer than they did, and whether their plan is
//! known to have changed. That both happened is not proof that one caused
//! the other, and nothing here says so.

use chrono::{DateTime, Utc};

use super::snapshot::{Ranked, Ranking};
use super::stats::Counters;
use super::store::PlanRecord;

/// Below this many calls in either period an average says little.
const MIN_CALLS: f64 = 5.0;
const MIN_RATIO: f64 = 1.5;
/// Extra time in the period that is worth anyone's attention.
const MIN_EXTRA_MS: f64 = 100.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlanKnowledge {
    /// A plan first seen in the recent period, and an older one.
    Changed,
    /// The same plan was seen before and in the recent period.
    Same,
    /// Not enough plans were captured to tell.
    #[default]
    Unknown,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Slower {
    /// The statement in the recent period.
    pub now: Ranked,
    pub before: Counters,
    /// Average time now over average time before.
    pub ratio: f64,
    /// What the recent calls took on top of what they used to take.
    pub extra_ms: f64,
    pub plan: PlanKnowledge,
}

impl Slower {
    /// Read the plan history, given when the recent period started.
    pub fn note_plans(&mut self, records: &[PlanRecord], start: DateTime<Utc>) {
        let new = records.iter().filter(|r| r.first_seen >= start);
        let old = records.iter().filter(|r| r.first_seen < start);
        // Shapes of plans from different origins differ for reasons other
        // than a new plan.
        let changed = new.clone().any(|n| {
            old.clone()
                .any(|o| o.origin == n.origin && o.shape != n.shape)
        });
        self.plan = if changed {
            PlanKnowledge::Changed
        } else if old.clone().any(|r| r.last_seen >= start) {
            PlanKnowledge::Same
        } else {
            PlanKnowledge::Unknown
        };
    }
}

/// Statements slower in `after` than in `before`, the most extra time first.
/// A statement whose counters are uncertain in either period is left out.
pub fn slower(before: &Ranking, after: &Ranking) -> Vec<Slower> {
    let mut out: Vec<Slower> = after
        .statements
        .iter()
        .filter_map(|now| {
            let then = before.statements.iter().find(|s| s.id == now.id)?;
            if now.maybe_earlier
                || then.maybe_earlier
                || now.counters.calls < MIN_CALLS
                || then.counters.calls < MIN_CALLS
            {
                return None;
            }
            let (was, is) = (then.counters.mean_ms()?, now.counters.mean_ms()?);
            let extra_ms = (is - was) * now.counters.calls;
            if was <= 0.0 || is / was < MIN_RATIO || extra_ms < MIN_EXTRA_MS {
                return None;
            }
            Some(Slower {
                now: now.clone(),
                before: then.counters,
                ratio: is / was,
                extra_ms,
                plan: PlanKnowledge::Unknown,
            })
        })
        .collect();
    out.sort_by(|a, b| b.extra_ms.total_cmp(&a.extra_ms));
    out
}

#[cfg(test)]
mod tests {
    use super::super::capture::Origin;
    use super::super::snapshot::rank;
    use super::super::snapshot::tests::{at, reading, statement};
    use super::*;

    fn ranking(statements: &[(&str, f64, f64)]) -> Ranking {
        let statements = statements
            .iter()
            .map(|(id, calls, ms)| statement(id, *calls, *ms))
            .collect();
        rank(&reading(0, statements), None)
    }

    #[test]
    fn only_a_clear_and_costly_slowdown_is_listed() {
        let before = ranking(&[
            ("slow", 100.0, 1_000.0),
            ("busier", 100.0, 1_000.0),
            ("rare", 2.0, 2.0),
            ("tiny", 100.0, 1.0),
        ]);
        let after = ranking(&[
            ("slow", 50.0, 2_000.0),
            // Ten times the calls, same average.
            ("busier", 1_000.0, 10_000.0),
            ("rare", 2.0, 900.0),
            ("tiny", 100.0, 3.0),
            ("new", 100.0, 9_000.0),
        ]);
        let found = slower(&before, &after);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].now.id, "slow");
        assert_eq!(found[0].ratio, 4.0);
        assert_eq!(found[0].extra_ms, 1_500.0);
        assert_eq!(found[0].before.rows_per_call(), Some(1.0));
    }

    #[test]
    fn a_plan_change_is_only_claimed_between_plans_of_one_origin() {
        let record = |shape: &str, origin, first, last| PlanRecord {
            first_seen: at(first),
            last_seen: at(last),
            origin,
            shape: shape.into(),
            mean_ms: None,
            plans: Vec::new(),
        };
        let judge = |records: &[PlanRecord]| {
            let mut found = slower(
                &ranking(&[("1", 10.0, 100.0)]),
                &ranking(&[("1", 10.0, 1_000.0)]),
            )
            .remove(0);
            found.note_plans(records, at(60));
            found.plan
        };
        let old = record("a", Origin::Stored, 0, 10);
        assert_eq!(
            judge(&[record("b", Origin::Stored, 70, 70), old.clone()]),
            PlanKnowledge::Changed
        );
        assert_eq!(
            judge(&[record("b", Origin::Measured, 70, 70), old.clone()]),
            PlanKnowledge::Unknown
        );
        assert_eq!(judge(&[old]), PlanKnowledge::Unknown);
        assert_eq!(
            judge(&[record("a", Origin::Stored, 0, 80)]),
            PlanKnowledge::Same
        );
    }
}
