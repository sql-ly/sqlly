//! Running totals turned into a period: what was counted between two
//! readings, and what cannot be known because the server started over.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::stats::{Counters, PlanRef, Reading, Source, Statement};

/// The totals of one reading, without any SQL text.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub taken_at: DateTime<Utc>,
    /// [`Source::id`]; totals of different sources never compare.
    pub source: String,
    /// [`Reading::server`]; totals of different servers never compare.
    #[serde(default)]
    pub server: Option<String>,
    pub since: Option<DateTime<Utc>>,
    /// The server had more statements than were read, so one that is absent
    /// here may still have been running.
    pub truncated: bool,
    pub entries: BTreeMap<String, Entry>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// [`Statement::id`]: the same statement across counter rows.
    pub id: String,
    pub token: Option<String>,
    pub calls: f64,
    pub total_ms: f64,
    pub rows: Option<f64>,
    pub hits: Option<f64>,
    pub reads: Option<f64>,
}

impl Snapshot {
    pub fn of(reading: &Reading) -> Self {
        Self {
            taken_at: reading.taken_at,
            source: reading.source.id().to_string(),
            server: reading.server.clone(),
            since: reading.since,
            truncated: reading.truncated,
            entries: reading
                .statements
                .iter()
                .map(|s| {
                    let entry = Entry {
                        id: s.id.clone(),
                        token: s.token.clone(),
                        calls: s.counters.calls,
                        total_ms: s.counters.total_ms,
                        rows: s.counters.rows,
                        hits: s.counters.hits,
                        reads: s.counters.reads,
                    };
                    (s.key.clone(), entry)
                })
                .collect(),
        }
    }
}

impl Snapshot {
    /// Whether `reading` counts on from this.
    pub fn precedes(&self, reading: &Reading) -> bool {
        self.source == reading.source.id() && self.server == reading.server
    }

    /// The reading this was, without text. `None` for another source.
    pub fn reading(&self, source: Source) -> Option<Reading> {
        (self.source == source.id()).then(|| Reading {
            source,
            server: self.server.clone(),
            taken_at: self.taken_at,
            period: None,
            since: self.since,
            statements: self
                .entries
                .iter()
                .map(|(key, entry)| Statement {
                    key: key.clone(),
                    id: entry.id.clone(),
                    token: entry.token.clone(),
                    counters: Counters {
                        calls: entry.calls,
                        total_ms: entry.total_ms,
                        rows: entry.rows,
                        hits: entry.hits,
                        reads: entry.reads,
                    },
                    ..Statement::default()
                })
                .collect(),
            truncated: self.truncated,
            hidden: 0,
            evicted: None,
            unnamed_ms: None,
        })
    }
}

/// The period a ranking covers, as far as it is known.
#[derive(Clone, Debug, PartialEq)]
pub enum Window {
    /// Counted by the server or between two readings.
    Between(DateTime<Utc>, DateTime<Utc>),
    /// Everything since the counters last started.
    SinceReset(DateTime<Utc>),
    /// Everything the server still remembers. It does not say since when.
    SinceUnknown,
}

/// One statement in a ranking.
#[derive(Clone, Debug, PartialEq)]
pub struct Ranked {
    pub id: String,
    pub text: Option<String>,
    pub sample: Option<String>,
    pub database: Option<String>,
    pub user: Option<String>,
    pub plan: Option<PlanRef>,
    pub plan_count: Option<i64>,
    pub counters: Counters,
    /// Share of the time of everything ranked.
    pub share: f64,
    /// The server started this statement's counters over inside the period,
    /// so runs before that are missing.
    pub restarted: bool,
    /// Not in the earlier reading, which was cut off: some of this may be
    /// from before the period.
    pub maybe_earlier: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Ranking {
    pub source: Source,
    pub window: Window,
    pub statements: Vec<Ranked>,
    /// All counters were reset inside the period.
    pub reset: bool,
    /// Only the statements with the most time were read.
    pub truncated: bool,
    pub hidden: usize,
    pub evicted: Option<i64>,
    pub unnamed_ms: Option<f64>,
}

/// What ran between `baseline` and `reading`. Without a baseline, or with one
/// from another source or server, the reading as it stands.
pub fn rank(reading: &Reading, baseline: Option<&Snapshot>) -> Ranking {
    let baseline = baseline.filter(|b| b.precedes(reading) && reading.period.is_none());
    let reset = baseline.is_some_and(|b| {
        // The server's clock may be off, so its two answers are compared with
        // each other first.
        reading.since.is_some_and(|since| match b.since {
            Some(old) => old != since,
            None => since > b.taken_at,
        })
    });
    let window = match (reading.period, baseline, reading.since) {
        (Some((from, to)), _, _) => Window::Between(from, to),
        (None, Some(_), Some(since)) if reset => Window::Between(since, reading.taken_at),
        (None, Some(b), _) => Window::Between(b.taken_at, reading.taken_at),
        (None, None, Some(since)) => Window::SinceReset(since),
        (None, None, None) => Window::SinceUnknown,
    };
    let mut by_id: BTreeMap<&str, (f64, Ranked)> = BTreeMap::new();
    for statement in &reading.statements {
        let (counters, restarted, maybe_earlier) = match baseline {
            Some(b) if !reset => since_baseline(statement, b),
            _ => (statement.counters, false, false),
        };
        if counters.calls <= 0.0 && counters.total_ms <= 0.0 {
            continue;
        }
        let new = Ranked {
            id: statement.id.clone(),
            text: statement.text.clone(),
            sample: statement.sample.clone(),
            database: statement.database.clone(),
            user: statement.user.clone(),
            plan: statement.plan.clone(),
            plan_count: statement.plan_count,
            counters,
            share: 0.0,
            restarted,
            maybe_earlier,
        };
        match by_id.get_mut(statement.id.as_str()) {
            None => {
                by_id.insert(&statement.id, (counters.total_ms, new));
            }
            Some((largest, kept)) => {
                let mut total = kept.counters;
                total.add(&counters);
                let restarted = kept.restarted || restarted;
                let maybe_earlier = kept.maybe_earlier || maybe_earlier;
                // Several users ran it: naming one would mislead.
                let user = (kept.user == new.user).then(|| new.user.clone()).flatten();
                // Text and plan come from the copy that cost the most.
                if counters.total_ms > *largest {
                    *largest = counters.total_ms;
                    *kept = new;
                }
                kept.counters = total;
                kept.restarted = restarted;
                kept.maybe_earlier = maybe_earlier;
                kept.user = user;
            }
        }
    }
    let mut statements: Vec<Ranked> = by_id.into_values().map(|(_, ranked)| ranked).collect();
    let total: f64 = statements.iter().map(|s| s.counters.total_ms).sum();
    if total > 0.0 {
        for statement in &mut statements {
            statement.share = statement.counters.total_ms / total;
        }
    }
    order(&mut statements, RankBy::Time);
    Ranking {
        source: reading.source,
        window,
        statements,
        reset,
        truncated: reading.truncated,
        hidden: reading.hidden,
        evicted: reading.evicted.filter(|n| *n > 0),
        unnamed_ms: reading.unnamed_ms.filter(|ms| *ms > 0.0),
    }
}

fn since_baseline(now: &Statement, baseline: &Snapshot) -> (Counters, bool, bool) {
    let Some(then) = baseline.entries.get(&now.key) else {
        return (now.counters, false, baseline.truncated);
    };
    let c = &now.counters;
    // A counter only ever grows, so a smaller one started over. A statement
    // that was dropped and came back can have overtaken some of its old
    // counters, but rarely all of them.
    let shrank = |now: Option<f64>, then: Option<f64>| {
        now.zip(then).is_some_and(|(now, then)| now + 0.001 < then)
    };
    let restarted = then.token != now.token
        || c.calls < then.calls
        || c.total_ms + 0.001 < then.total_ms
        || shrank(c.rows, then.rows)
        || shrank(c.reads, then.reads)
        // Read apart from the disk reads it is computed from, so it can dip.
        || (then.reads.is_none() && shrank(c.hits, then.hits));
    if restarted {
        return (*c, true, false);
    }
    let less = |now: Option<f64>, then: Option<f64>| Some((now? - then?).max(0.0));
    let delta = Counters {
        calls: c.calls - then.calls,
        total_ms: (c.total_ms - then.total_ms).max(0.0),
        rows: less(c.rows, then.rows),
        hits: less(c.hits, then.hits),
        reads: less(c.reads, then.reads),
    };
    (delta, false, false)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RankBy {
    #[default]
    Time,
    Calls,
    Rows,
    /// Lowest share of blocks found in memory first.
    CacheHit,
}

impl RankBy {
    pub const ALL: [Self; 4] = [Self::Time, Self::Calls, Self::Rows, Self::CacheHit];
}

/// Sort for reading. Statements without the figure go last.
pub fn order(statements: &mut [Ranked], by: RankBy) {
    let value = |s: &Ranked| match by {
        RankBy::Time => Some(s.counters.total_ms),
        RankBy::Calls => Some(s.counters.calls),
        RankBy::Rows => s.counters.rows,
        RankBy::CacheHit => s.counters.cache_hit().map(|hit| -hit),
    };
    statements.sort_by(|a, b| {
        let (x, y) = (
            value(a).unwrap_or(f64::NEG_INFINITY),
            value(b).unwrap_or(f64::NEG_INFINITY),
        );
        y.total_cmp(&x)
            .then_with(|| b.counters.total_ms.total_cmp(&a.counters.total_ms))
            .then_with(|| a.id.cmp(&b.id))
    });
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn at(minute: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000 + minute * 60, 0).unwrap()
    }

    pub fn statement(id: &str, calls: f64, total_ms: f64) -> Statement {
        Statement {
            key: format!("10:{id}"),
            id: id.into(),
            text: Some(format!("SELECT {id}")),
            counters: Counters {
                calls,
                total_ms,
                rows: Some(calls),
                hits: Some(calls * 9.0),
                reads: Some(calls),
            },
            ..Statement::default()
        }
    }

    pub fn reading(minute: i64, statements: Vec<Statement>) -> Reading {
        Reading {
            source: Source::PgStatStatements,
            server: None,
            taken_at: at(minute),
            period: None,
            since: Some(at(-1000)),
            statements,
            truncated: false,
            hidden: 0,
            evicted: None,
            unnamed_ms: None,
        }
    }

    #[test]
    fn a_ranking_covers_only_what_ran_between_two_readings() {
        let before = Snapshot::of(&reading(
            0,
            vec![statement("1", 1000.0, 90_000.0), statement("2", 1.0, 5.0)],
        ));
        let now = reading(
            60,
            vec![
                statement("1", 1001.0, 90_010.0),
                statement("2", 11.0, 505.0),
            ],
        );
        let ranking = rank(&now, Some(&before));
        assert_eq!(ranking.window, Window::Between(at(0), at(60)));
        assert_eq!(ranking.statements[0].id, "2");
        assert_eq!(ranking.statements[0].counters.calls, 10.0);
        assert_eq!(ranking.statements[0].counters.mean_ms(), Some(50.0));
        // Without a baseline the old giant still leads, and the window says
        // how far back that goes.
        let all = rank(&now, None);
        assert_eq!(all.statements[0].id, "1");
        assert_eq!(all.window, Window::SinceReset(at(-1000)));
    }

    #[test]
    fn a_full_reset_moves_the_start_of_the_period() {
        let before = Snapshot::of(&reading(0, vec![statement("1", 5.0, 50.0)]));
        let mut now = reading(60, vec![statement("1", 9.0, 90.0)]);
        now.since = Some(at(30));
        let ranking = rank(&now, Some(&before));
        assert!(ranking.reset);
        assert_eq!(ranking.window, Window::Between(at(30), at(60)));
        // All nine calls came after the reset; subtracting would say four.
        assert_eq!(ranking.statements[0].counters.calls, 9.0);
    }

    #[test]
    fn one_restarted_statement_is_flagged_and_never_negative() {
        let before = Snapshot::of(&reading(0, vec![statement("1", 50.0, 500.0)]));
        let ranking = rank(&reading(60, vec![statement("1", 3.0, 30.0)]), Some(&before));
        assert!(ranking.statements[0].restarted);
        assert_eq!(ranking.statements[0].counters.calls, 3.0);
    }

    #[test]
    fn an_absent_statement_is_only_new_if_the_baseline_was_complete() {
        let mut before = Snapshot::of(&reading(0, vec![]));
        let now = reading(60, vec![statement("1", 3.0, 30.0)]);
        assert!(!rank(&now, Some(&before)).statements[0].maybe_earlier);
        before.truncated = true;
        assert!(rank(&now, Some(&before)).statements[0].maybe_earlier);
    }

    #[test]
    fn a_snapshot_of_another_source_is_not_subtracted() {
        let mut before = Snapshot::of(&reading(0, vec![statement("1", 3.0, 30.0)]));
        before.source = "digests".into();
        let ranking = rank(&reading(60, vec![statement("1", 3.0, 30.0)]), Some(&before));
        assert_eq!(ranking.statements.len(), 1);
        assert_eq!(ranking.window, Window::SinceReset(at(-1000)));
    }

    #[test]
    fn a_snapshot_of_another_server_is_not_subtracted() {
        let mut then = reading(0, vec![statement("1", 3.0, 30.0)]);
        then.server = Some("replica-1".into());
        let mut now = reading(60, vec![statement("1", 5.0, 50.0)]);
        now.server = Some("replica-2".into());
        let ranking = rank(&now, Some(&Snapshot::of(&then)));
        assert_eq!(ranking.statements[0].counters.calls, 5.0);
        assert_eq!(ranking.window, Window::SinceReset(at(-1000)));
        now.server = Some("replica-1".into());
        let ranking = rank(&now, Some(&Snapshot::of(&then)));
        assert_eq!(ranking.statements[0].counters.calls, 2.0);
    }

    #[test]
    fn a_statement_that_came_back_busier_has_still_restarted() {
        let before = Snapshot::of(&reading(0, vec![statement("1", 50.0, 500.0)]));
        let mut back = statement("1", 60.0, 600.0);
        back.counters.rows = Some(10.0);
        let ranking = rank(&reading(60, vec![back]), Some(&before));
        assert!(ranking.statements[0].restarted);
        assert_eq!(ranking.statements[0].counters.calls, 60.0);
    }

    #[test]
    fn users_of_one_statement_are_added_up() {
        let mut other = statement("1", 2.0, 80.0);
        other.key = "11:1".into();
        other.user = Some("app".into());
        let ranking = rank(&reading(0, vec![statement("1", 1.0, 20.0), other]), None);
        assert_eq!(ranking.statements.len(), 1);
        assert_eq!(ranking.statements[0].counters.total_ms, 100.0);
        assert_eq!(ranking.statements[0].user, None);
        assert_eq!(ranking.statements[0].share, 1.0);
    }

    #[test]
    fn unknown_figures_sort_last() {
        let mut unknown = statement("1", 9.0, 900.0);
        unknown.counters.hits = None;
        let mut warm = statement("2", 1.0, 1.0);
        warm.counters.reads = Some(0.0);
        let cold = statement("3", 1.0, 1.0);
        let mut ranking = rank(&reading(0, vec![unknown, warm, cold]), None);
        order(&mut ranking.statements, RankBy::CacheHit);
        let ids: Vec<&str> = ranking.statements.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["3", "2", "1"]);
    }
}
