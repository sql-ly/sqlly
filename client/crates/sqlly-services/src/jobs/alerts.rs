//! When a job may speak: the pure decision of what to send after a run.
//!
//! A run produces signals (a failure, a true condition, a KPI past its
//! threshold). Each signal has a key; the job's state file remembers which
//! keys are firing, so an alert goes out only when a key starts firing (and,
//! optionally, a recovery note when it stops), never on every run. During
//! quiet hours only critical alerts go out; others wait and are sent at the
//! first run after quiet hours if still firing.

use std::collections::BTreeMap;

use chrono::NaiveTime;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Info,
    Warning,
    Critical,
}

impl Severity {
    pub const NAMES: [&'static str; 3] = ["info", "warning", "critical"];
}

impl std::str::FromStr for Severity {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        match text {
            "info" => Ok(Severity::Info),
            "warning" => Ok(Severity::Warning),
            "critical" => Ok(Severity::Critical),
            other => Err(format!("unknown severity '{other}'")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuietHours {
    pub start: NaiveTime,
    pub end: NaiveTime,
}

impl QuietHours {
    /// `22:00-07:00` (may wrap past midnight).
    pub fn parse(text: &str) -> Result<Self, String> {
        let (a, b) = text
            .split_once('-')
            .ok_or_else(|| format!("quiet hours look like 22:00-07:00, got '{text}'"))?;
        let time = |t: &str| {
            NaiveTime::parse_from_str(t.trim(), "%H:%M")
                .map_err(|_| format!("'{}' is not a HH:MM time", t.trim()))
        };
        Ok(Self {
            start: time(a)?,
            end: time(b)?,
        })
    }

    pub fn contains(&self, now: NaiveTime) -> bool {
        if self.start <= self.end {
            now >= self.start && now < self.end
        } else {
            now >= self.start || now < self.end
        }
    }
}

fn yes() -> bool {
    true
}

fn warning() -> Severity {
    Severity::Warning
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlertConfig {
    #[serde(default = "yes")]
    pub on_failure: bool,
    #[serde(default = "yes")]
    pub on_assertion: bool,
    #[serde(default = "yes")]
    pub on_kpi: bool,
    /// Alert when a cell's output was cut short. Off unless asked for.
    #[serde(default)]
    pub on_incomplete: bool,
    /// Let checks and KPIs over incomplete data alert. Off unless asked for.
    #[serde(default)]
    pub include_incomplete: bool,
    #[serde(default)]
    pub quiet_hours: Option<QuietHours>,
    #[serde(default = "warning")]
    pub min_severity: Severity,
    #[serde(default = "yes")]
    pub notify_recovery: bool,
}

impl Default for AlertConfig {
    fn default() -> Self {
        Self {
            on_failure: true,
            on_assertion: true,
            on_kpi: true,
            on_incomplete: false,
            include_incomplete: false,
            quiet_hours: None,
            min_severity: Severity::Warning,
            notify_recovery: true,
        }
    }
}

/// A condition that holds after a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signal {
    pub key: String,
    pub severity: Severity,
    pub title: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct KeyState {
    /// A notification for the current firing spell went out (or was
    /// deliberately not sent, below the minimum severity).
    pub notified: bool,
    pub severity: Option<Severity>,
}

/// Firing keys, kept in the job's state file.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AlertState {
    #[serde(default)]
    pub firing: BTreeMap<String, KeyState>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationKind {
    Firing,
    Resolved,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Notification {
    pub key: String,
    pub kind: NotificationKind,
    pub severity: Severity,
    pub title: String,
}

/// What to send now, and the state to keep.
pub fn decide(
    config: &AlertConfig,
    previous: &AlertState,
    current: &[Signal],
    now_local: NaiveTime,
) -> (Vec<Notification>, AlertState) {
    let quiet = config.quiet_hours.is_some_and(|q| q.contains(now_local));
    let mut next = AlertState::default();
    let mut out = Vec::new();
    for signal in current {
        let before = previous.firing.get(&signal.key);
        let below = signal.severity < config.min_severity;
        let held = quiet && signal.severity < Severity::Critical;
        let send = match before {
            Some(state) if state.notified => false,
            _ => !below && !held,
        };
        if send {
            out.push(Notification {
                key: signal.key.clone(),
                kind: NotificationKind::Firing,
                severity: signal.severity,
                title: signal.title.clone(),
            });
        }
        next.firing.insert(
            signal.key.clone(),
            KeyState {
                notified: before.is_some_and(|s| s.notified) || send || below,
                severity: Some(signal.severity),
            },
        );
    }
    for (key, state) in &previous.firing {
        if next.firing.contains_key(key) {
            continue;
        }
        let severity = state.severity.unwrap_or(Severity::Warning);
        if state.notified && config.notify_recovery && !quiet && severity >= config.min_severity {
            out.push(Notification {
                key: key.clone(),
                kind: NotificationKind::Resolved,
                severity: Severity::Info,
                title: format!("{key} is back to normal"),
            });
        }
    }
    (out, next)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(h: u32, m: u32) -> NaiveTime {
        NaiveTime::from_hms_opt(h, m, 0).unwrap()
    }

    fn signal(key: &str, severity: Severity) -> Signal {
        Signal {
            key: key.into(),
            severity,
            title: key.into(),
        }
    }

    #[test]
    fn alerts_only_on_transitions() {
        let config = AlertConfig::default();
        let failing = [signal("failure", Severity::Critical)];
        let (sent, state) = decide(&config, &AlertState::default(), &failing, t(12, 0));
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].kind, NotificationKind::Firing);
        // Still failing: nothing new.
        let (sent, state) = decide(&config, &state, &failing, t(13, 0));
        assert!(sent.is_empty());
        // Recovered: one recovery note, then silence.
        let (sent, state) = decide(&config, &state, &[], t(14, 0));
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].kind, NotificationKind::Resolved);
        let (sent, _) = decide(&config, &state, &[], t(15, 0));
        assert!(sent.is_empty());
    }

    #[test]
    fn quiet_hours_hold_non_critical_alerts_until_they_end() {
        let config = AlertConfig {
            quiet_hours: Some(QuietHours::parse("22:00-07:00").unwrap()),
            ..AlertConfig::default()
        };
        let warn = [signal("assertion:checks", Severity::Warning)];
        let (sent, state) = decide(&config, &AlertState::default(), &warn, t(23, 30));
        assert!(sent.is_empty());
        assert!(!state.firing["assertion:checks"].notified);
        // Critical alerts break through.
        let crit = [signal("failure", Severity::Critical)];
        let (sent, _) = decide(&config, &AlertState::default(), &crit, t(2, 0));
        assert_eq!(sent.len(), 1);
        // After quiet hours, the held alert goes out once.
        let (sent, state) = decide(&config, &state, &warn, t(7, 5));
        assert_eq!(sent.len(), 1);
        let (sent, _) = decide(&config, &state, &warn, t(8, 0));
        assert!(sent.is_empty());
        // A held alert that cleared during quiet hours never goes out.
        let (_, held) = decide(&config, &AlertState::default(), &warn, t(23, 0));
        let (sent, _) = decide(&config, &held, &[], t(9, 0));
        assert!(sent.is_empty());
    }

    #[test]
    fn severity_floor_suppresses_without_repeating() {
        let config = AlertConfig {
            min_severity: Severity::Critical,
            ..AlertConfig::default()
        };
        let warn = [signal("kpi:revenue", Severity::Warning)];
        let (sent, state) = decide(&config, &AlertState::default(), &warn, t(12, 0));
        assert!(sent.is_empty());
        let (sent, state) = decide(&config, &state, &warn, t(13, 0));
        assert!(sent.is_empty());
        let (sent, _) = decide(&config, &state, &[], t(14, 0));
        assert!(sent.is_empty(), "no recovery for an alert never sent");
    }

    #[test]
    fn quiet_hours_parse_and_wrap() {
        let q = QuietHours::parse("22:00-07:00").unwrap();
        assert!(q.contains(t(23, 0)) && q.contains(t(3, 0)) && !q.contains(t(7, 0)));
        let day = QuietHours::parse("12:00-13:00").unwrap();
        assert!(day.contains(t(12, 30)) && !day.contains(t(13, 0)));
        assert!(QuietHours::parse("late").is_err());
    }
}
