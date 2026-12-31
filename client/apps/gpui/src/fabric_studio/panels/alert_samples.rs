//! What the sections read, as samples for the alert rules of DevOps.
//!
//! A subject holds names and no translated words, so it stays the same from
//! reading to reading, and a rule's text filter works in every language.

use std::collections::BTreeMap;

use sqlly_fabric::capacity::facts::PAUSE_SPIKE_PCT;
use sqlly_fabric::capacity::health::{StateChange, Window as CapacityWindow, summarize};
use sqlly_fabric::devops::alerts::{AlertKind, AlertSample};
use sqlly_fabric::monitor::live::LiveSession;
use sqlly_fabric::onelake_ops::mirroring::LagValue;

use super::super::*;

/// One sample per running query. The start time is part of the subject: the
/// next query in the same session is another problem. Without it one long
/// query would hide the next, so such a row is left out.
pub(super) fn long_queries(
    item: &str,
    sessions: &[Option<LiveSession>],
    at: DateTime<Utc>,
) -> Vec<AlertSample> {
    sessions
        .iter()
        .flatten()
        .filter_map(|session| {
            let elapsed = session.elapsed_ms.filter(|ms| *ms >= 0)?;
            let start = session.start_time.as_deref()?;
            let login = session.login.as_deref().unwrap_or("?");
            Some(AlertSample {
                kind: AlertKind::LongRunningQuery,
                subject: format!("{item}: {login} #{} ({start})", session.session_id),
                value: elapsed as f64 / 1000.0,
                observed_at: at,
            })
        })
        .collect()
}

// The browser build has no live mirroring read.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(super) fn mirror_lags(item: &str, lags: &[LagValue]) -> Vec<AlertSample> {
    lags.iter()
        .map(|lag| AlertSample {
            kind: AlertKind::MirroringLag,
            subject: format!("{item}: {}", lag.table),
            value: lag.seconds,
            observed_at: lag.observed_at,
        })
        .collect()
}

/// The newest window of each capacity. An old window, a paused capacity and
/// the bill of a pause say nothing about how busy the capacity is now.
pub(super) fn capacity_use(
    windows: &[CapacityWindow],
    states: &BTreeMap<String, StateChange>,
    now: DateTime<Utc>,
) -> Vec<AlertSample> {
    let all = summarize(windows, states);
    all.iter()
        .filter(|h| !h.is_stale(now) && !h.is_paused())
        .filter(|h| h.latest.utilization_pct() < PAUSE_SPIKE_PCT.value)
        .map(|h| {
            let (id, name) = (&h.latest.capacity_id, &h.latest.capacity_name);
            let twin = all
                .iter()
                .any(|o| o.latest.capacity_id != *id && o.latest.capacity_name == *name);
            AlertSample {
                kind: AlertKind::CapacityUtilization,
                subject: match (name.is_empty(), twin) {
                    (true, _) => id.clone(),
                    (false, true) => format!("{name} ({id})"),
                    (false, false) => name.clone(),
                },
                value: h.latest.utilization_pct(),
                observed_at: h.latest.start,
            }
        })
        .collect()
}

impl FabricStudioView {
    /// Hands readings of live data to the alert rules. The sample tenant has
    /// alerts of its own.
    pub(super) fn push_read_samples(&mut self, samples: &[AlertSample], cx: &mut Context<Self>) {
        if !samples.is_empty() && matches!(self.state.mode, Mode::Live { .. }) {
            self.push_alert_samples(samples, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone as _;
    use sqlly_fabric::devops::alerts::{AlertEngine, AlertRule};
    use sqlly_fabric::monitor::query_text::QueryText;
    use sqlly_fabric::onelake_ops::mirroring::LagBasis;

    fn at(minute: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 27, 10, minute, 0).unwrap()
    }

    fn session(start: Option<&str>, elapsed_ms: Option<i64>) -> Option<LiveSession> {
        Some(LiveSession {
            session_id: 53,
            login: Some("ana@larkspur.example".into()),
            program: None,
            status: None,
            login_time: None,
            start_time: start.map(str::to_string),
            elapsed_ms,
            blocked_by: None,
            open_transactions: None,
            text: Some(QueryText {
                text: "SELECT secret".into(),
                cut: false,
            }),
        })
    }

    fn window(id: &str, name: &str, minute: u32, pct: f64) -> CapacityWindow {
        CapacityWindow {
            capacity_id: id.into(),
            capacity_name: name.into(),
            sku: "F2".into(),
            start: at(minute),
            units: 2.0,
            used_ms: pct / 100.0 * 2.0 * 1000.0 * 30.0,
            interactive_ms: 0.0,
            background_ms: 0.0,
            delay_pct: 0.0,
            interactive_rejection_pct: 0.0,
            background_rejection_pct: 0.0,
            carried_ms: 0.0,
        }
    }

    #[test]
    fn a_running_query_is_measured_in_seconds_and_alerts_once() {
        let rule = AlertRule {
            id: 1,
            kind: AlertKind::LongRunningQuery,
            threshold: 60.0,
            repeat_minutes: 0,
            subject_filter: String::new(),
            enabled: true,
        };
        let mut engine = AlertEngine::new(at(0));
        let mut alerts = |start: &str, ms: i64, minute: u32| {
            let samples = long_queries("Sales WH", &[session(Some(start), Some(ms))], at(minute));
            engine
                .evaluate(std::slice::from_ref(&rule), &samples, at(minute))
                .len()
        };
        assert_eq!(alerts("10:00", 59_000, 1), 0);
        assert_eq!(alerts("10:00", 120_000, 2), 1);
        assert_eq!(alerts("10:00", 180_000, 3), 0, "the same query");
        assert_eq!(alerts("10:04", 61_000, 5), 1, "the next query");
    }

    #[test]
    fn idle_sessions_are_left_out_and_query_text_stays_out_of_subjects() {
        let rows = [
            None,
            session(None, Some(5_000)),
            session(Some("10:00"), None),
            session(Some("10:00"), Some(5_000)),
        ];
        let samples = long_queries("Sales WH", &rows, at(1));
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].value, 5.0);
        assert!(!samples[0].subject.contains("secret"));
    }

    #[test]
    fn each_mirrored_table_is_its_own_subject() {
        let lag = |table: &str| LagValue {
            table: table.into(),
            seconds: 90.0,
            basis: LagBasis::ReportedDelay,
            observed_at: at(3),
        };
        let samples = mirror_lags("Orders", &[lag("dbo.a"), lag("dbo.b")]);
        assert_eq!(samples[0].subject, "Orders: dbo.a");
        assert_ne!(samples[0].subject, samples[1].subject);
        assert_eq!(samples[1].observed_at, at(3));
    }

    #[test]
    fn capacity_use_is_the_newest_window_of_each_capacity() {
        let windows = [
            window("a", "Prod", 1, 20.0),
            window("a", "Prod", 9, 80.0),
            window("b", "Prod", 9, 30.0),
            window("c", "", 9, 40.0),
            window("d", "Old", 1, 90.0),
            window("e", "Paused", 9, PAUSE_SPIKE_PCT.value + 1.0),
        ];
        let samples = capacity_use(&windows, &BTreeMap::new(), at(10));
        let mut found: Vec<(&str, i64)> = samples
            .iter()
            .map(|s| (s.subject.as_str(), s.value.round() as i64))
            .collect();
        found.sort();
        assert_eq!(found, [("Prod (a)", 80), ("Prod (b)", 30), ("c", 40)]);
        assert!(samples.iter().all(|s| s.observed_at == at(9)));
    }
}
