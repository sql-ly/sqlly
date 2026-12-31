//! Alert rules and when they fire.
//!
//! Other parts of the app hand in [`AlertSample`]s; an [`AlertEngine`]
//! compares them with the user's rules. It runs only while the app is open.
//! One problem alerts once, then again after the rule's repeat time, or
//! after it cleared and came back.

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::jobs::{JobInstance, JobStatus};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertKind {
    /// `value` is how long the query has run, in seconds.
    LongRunningQuery,
    /// `value` is the lag in seconds.
    MirroringLag,
    /// `value` is the percentage of the capacity in use.
    CapacityUtilization,
    /// One failed run; `value` is 1 and `subject` names the run.
    JobFailed,
}

impl AlertKind {
    pub const ALL: [Self; 4] = [
        Self::LongRunningQuery,
        Self::MirroringLag,
        Self::CapacityUtilization,
        Self::JobFailed,
    ];

    /// A failed run is a fact, not a level: it has no limit and no repeat.
    pub fn has_threshold(self) -> bool {
        self != Self::JobFailed
    }
}

/// One reading of something an alert can watch.
#[derive(Clone, Debug, PartialEq)]
pub struct AlertSample {
    pub kind: AlertKind,
    /// What was read, as the user knows it. The same thing keeps the same
    /// subject from reading to reading.
    pub subject: String,
    pub value: f64,
    pub observed_at: DateTime<Utc>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AlertRule {
    pub id: u64,
    pub kind: AlertKind,
    /// Fires at this value or above; ignored for failed jobs.
    pub threshold: f64,
    /// Minutes before a problem that still holds alerts again; 0 is never.
    pub repeat_minutes: u32,
    /// Only subjects containing this text; empty is every subject.
    #[serde(default)]
    pub subject_filter: String,
    pub enabled: bool,
}

impl AlertRule {
    pub fn is_valid(&self) -> bool {
        !self.kind.has_threshold() || (self.threshold.is_finite() && self.threshold > 0.0)
    }

    fn covers(&self, sample: &AlertSample) -> bool {
        let filter = self.subject_filter.trim().to_lowercase();
        self.enabled
            && self.is_valid()
            && self.kind == sample.kind
            && (filter.is_empty() || sample.subject.to_lowercase().contains(&filter))
    }
}

/// An alert to show now.
#[derive(Clone, Debug, PartialEq)]
pub struct Alert {
    pub rule: AlertRule,
    pub sample: AlertSample,
    /// The same problem alerted before and has not cleared.
    pub repeated: bool,
}

#[derive(Clone, Debug)]
struct Seen {
    observed_at: DateTime<Utc>,
    /// When it last alerted; `None` once it cleared.
    alerted_at: Option<DateTime<Utc>>,
}

/// Failed runs older than this are history, not news.
const FAILURE_WINDOW_HOURS: i64 = 24;
/// How long a subject that is no longer read is remembered.
const FORGET_AFTER_HOURS: i64 = 48;

pub struct AlertEngine {
    started_at: DateTime<Utc>,
    seen: BTreeMap<(u64, String), Seen>,
}

impl AlertEngine {
    /// Failures from before `started_at` never alert, so opening the app
    /// does not replay old ones.
    pub fn new(started_at: DateTime<Utc>) -> Self {
        Self {
            started_at,
            seen: BTreeMap::new(),
        }
    }

    pub fn evaluate(
        &mut self,
        rules: &[AlertRule],
        samples: &[AlertSample],
        now: DateTime<Utc>,
    ) -> Vec<Alert> {
        let mut out = Vec::new();
        let oldest_failure = self
            .started_at
            .max(now - Duration::hours(FAILURE_WINDOW_HOURS));
        for sample in samples.iter().filter(|s| s.value.is_finite()) {
            for rule in rules.iter().filter(|r| r.covers(sample)) {
                let key = (rule.id, sample.subject.clone());
                let before = self.seen.get(&key).cloned();
                if !rule.kind.has_threshold() {
                    if before.is_none() && sample.observed_at >= oldest_failure {
                        self.remember(key, sample, Some(now));
                        out.push(Alert {
                            rule: rule.clone(),
                            sample: sample.clone(),
                            repeated: false,
                        });
                    }
                    continue;
                }
                // The same or an older reading says nothing new.
                if before
                    .as_ref()
                    .is_some_and(|b| sample.observed_at <= b.observed_at)
                {
                    continue;
                }
                let alerted_at = before.and_then(|b| b.alerted_at);
                if sample.value < rule.threshold {
                    self.remember(key, sample, None);
                    continue;
                }
                let due = alerted_at.is_none_or(|at| {
                    rule.repeat_minutes > 0
                        && now - at >= Duration::minutes(i64::from(rule.repeat_minutes))
                });
                self.remember(key, sample, if due { Some(now) } else { alerted_at });
                if due {
                    out.push(Alert {
                        rule: rule.clone(),
                        sample: sample.clone(),
                        repeated: alerted_at.is_some(),
                    });
                }
            }
        }
        self.seen.retain(|(rule, _), seen| {
            now - seen.observed_at < Duration::hours(FORGET_AFTER_HOURS)
                && rules.iter().any(|r| r.id == *rule)
        });
        out
    }

    fn remember(
        &mut self,
        key: (u64, String),
        sample: &AlertSample,
        alerted_at: Option<DateTime<Utc>>,
    ) {
        self.seen.insert(
            key,
            Seen {
                observed_at: sample.observed_at,
                alerted_at,
            },
        );
    }
}

/// A sample for each failed run. `name` gives an item's name.
pub fn failed_job_samples(
    runs: &[JobInstance],
    name: impl Fn(&JobInstance) -> String,
) -> Vec<AlertSample> {
    runs.iter()
        .filter(|r| r.status == JobStatus::Failed)
        .filter_map(|r| {
            Some(AlertSample {
                kind: AlertKind::JobFailed,
                subject: format!("{} ({})", name(r), r.id),
                value: 1.0,
                observed_at: r.end.or(r.start)?,
            })
        })
        .collect()
}

const STORE_VERSION: u64 = 1;

/// The rules as saved on this computer.
pub fn rules_to_json(rules: &[AlertRule]) -> String {
    serde_json::json!({ "version": STORE_VERSION, "rules": rules }).to_string()
}

/// Rules read from a saved file, and whether part of it was unusable.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LoadedRules {
    pub rules: Vec<AlertRule>,
    /// Something was skipped; keep a copy of the file before saving over it.
    pub damaged: bool,
}

/// Reads as many rules as can be read; a broken rule never costs the others.
pub fn rules_from_json(text: &str) -> LoadedRules {
    let entries = serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .filter(|root| root.get("version").and_then(|v| v.as_u64()) == Some(STORE_VERSION))
        .and_then(|root| root.get("rules")?.as_array().cloned());
    let Some(entries) = entries else {
        return LoadedRules {
            rules: Vec::new(),
            damaged: true,
        };
    };
    let mut out = LoadedRules::default();
    for entry in entries {
        match serde_json::from_value::<AlertRule>(entry) {
            Ok(rule) if rule.is_valid() && !out.rules.iter().any(|r| r.id == rule.id) => {
                out.rules.push(rule);
            }
            _ => out.damaged = true,
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(minute: i64) -> DateTime<Utc> {
        DateTime::<Utc>::UNIX_EPOCH + Duration::days(20_000) + Duration::minutes(minute)
    }

    fn rule(kind: AlertKind, threshold: f64, repeat_minutes: u32) -> AlertRule {
        AlertRule {
            id: 1,
            kind,
            threshold,
            repeat_minutes,
            subject_filter: String::new(),
            enabled: true,
        }
    }

    fn sample(kind: AlertKind, value: f64, minute: i64) -> AlertSample {
        AlertSample {
            kind,
            subject: "Sales".into(),
            value,
            observed_at: at(minute),
        }
    }

    /// How many alerts each reading `(minute, value)` raises.
    fn fires(rule: AlertRule, readings: &[(i64, f64)]) -> Vec<usize> {
        let mut engine = AlertEngine::new(at(0));
        readings
            .iter()
            .map(|(m, v)| {
                engine
                    .evaluate(
                        std::slice::from_ref(&rule),
                        &[sample(rule.kind, *v, *m)],
                        at(*m),
                    )
                    .len()
            })
            .collect()
    }

    #[test]
    fn a_problem_alerts_once_until_it_clears() {
        let r = rule(AlertKind::MirroringLag, 60.0, 0);
        assert_eq!(
            fires(
                r,
                &[
                    (1, 59.0),
                    (2, 60.0),
                    (3, 90.0),
                    (999, 90.0),
                    (1000, 5.0),
                    (1001, 70.0)
                ]
            ),
            [0, 1, 0, 0, 0, 1]
        );
    }

    #[test]
    fn a_problem_that_holds_alerts_again_after_the_repeat_time() {
        let r = rule(AlertKind::CapacityUtilization, 80.0, 30);
        assert_eq!(
            fires(r, &[(1, 90.0), (30, 90.0), (31, 90.0), (32, 90.0)]),
            [1, 0, 1, 0]
        );
    }

    #[test]
    fn an_old_reading_does_not_alert_again() {
        let r = rule(AlertKind::CapacityUtilization, 80.0, 1);
        let mut engine = AlertEngine::new(at(0));
        let same = sample(r.kind, 90.0, 1);
        assert_eq!(
            engine
                .evaluate(std::slice::from_ref(&r), std::slice::from_ref(&same), at(1))
                .len(),
            1
        );
        assert!(engine.evaluate(&[r], &[same], at(50)).is_empty());
    }

    #[test]
    fn a_failed_run_alerts_once_and_old_failures_never() {
        let r = rule(AlertKind::JobFailed, 0.0, 5);
        let mut engine = AlertEngine::new(at(10));
        let old = AlertSample {
            subject: "old".into(),
            ..sample(r.kind, 1.0, 9)
        };
        let new = sample(r.kind, 1.0, 11);
        for (minute, expected) in [(11, 1), (60, 0), (60 * 72, 0)] {
            let got = engine.evaluate(
                std::slice::from_ref(&r),
                &[old.clone(), new.clone()],
                at(minute),
            );
            assert_eq!(got.len(), expected, "minute {minute}");
        }
    }

    #[test]
    fn a_rule_covers_only_its_kind_subject_and_when_on() {
        let mut r = rule(AlertKind::LongRunningQuery, 10.0, 0);
        r.subject_filter = " SALES ".into();
        assert_eq!(fires(r.clone(), &[(1, 20.0)]), [1]);
        assert_eq!(fires(r.clone(), &[(1, f64::NAN)]), [0]);
        r.subject_filter = "other".into();
        assert_eq!(fires(r.clone(), &[(1, 20.0)]), [0]);
        r.subject_filter.clear();
        r.enabled = false;
        assert_eq!(fires(r, &[(1, 20.0)]), [0]);
    }

    #[test]
    fn a_damaged_file_keeps_the_rules_that_can_be_read() {
        let good = rule(AlertKind::MirroringLag, 60.0, 30);
        let text = rules_to_json(std::slice::from_ref(&good));
        assert_eq!(
            rules_from_json(&text),
            LoadedRules {
                rules: vec![good.clone()],
                damaged: false
            }
        );
        let partly = text.replace("\"rules\":[", "\"rules\":[{\"id\":9},");
        assert_eq!(
            rules_from_json(&partly),
            LoadedRules {
                rules: vec![good],
                damaged: true
            }
        );
        for broken in ["", "{", "[]", "{\"version\":2,\"rules\":[]}"] {
            assert_eq!(
                rules_from_json(broken),
                LoadedRules {
                    rules: vec![],
                    damaged: true
                }
            );
        }
    }
}
