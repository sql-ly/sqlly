//! Debug builds only: canned stage results for capturing screenshots of the
//! panel without a Kusto cluster. Enabled by the
//! `SQLLY_DEBUG_KQL_DEBUGGER_DEMO` environment variable; compiled out of
//! release builds entirely.

use sqlly_core::{CellValue, ResultColumn};

use sqlly_lang::kql::join_detective::{JoinProbeKind, JoinSide};
use sqlly_lang::kql::json_path::Literal;
use sqlly_lang::kql::lost_row::KeySpec;

use super::model::{Dispatch, Phase, ProbeTarget, RequestOutcome};
use super::what_if::Side;

const VAR: &str = "SQLLY_DEBUG_KQL_DEBUGGER_DEMO";

pub fn enabled() -> bool {
    std::env::var_os(VAR).is_some()
}

/// A detective state the panel drives itself into for screenshots:
/// `SQLLY_DEBUG_KQL_DEBUGGER_DEMO=lost-row`, `join` or `what-if`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scenario {
    LostRow,
    Join,
    WhatIf,
}

pub fn scenario() -> Option<Scenario> {
    match std::env::var(VAR).ok()?.as_str() {
        "lost-row" => Some(Scenario::LostRow),
        "join" => Some(Scenario::Join),
        "what-if" => Some(Scenario::WhatIf),
        _ => None,
    }
}

/// The spec example query the stage answers below are written for.
pub const EVENTS_QUERY: &str = "Events\n| where Timestamp > ago(7d)\n| where Severity == \"Error\"\n| summarize count() by Service\n| top 10 by count_";

pub const JOIN_QUERY: &str = "Orders\n| where Timestamp > ago(1d)\n| join (Customers | where Active) on CustomerId\n| summarize Revenue = sum(Amount) by Region";

/// The row the lost-row scenario follows.
pub fn lost_row_key() -> KeySpec {
    KeySpec {
        column: "Message".into(),
        value: Literal::String(LOST_MESSAGE.into()),
    }
}

const LOST_MESSAGE: &str = "request 1042 took 812 ms";

/// The what-if scenario's candidate for stage 3.
pub const WHAT_IF_CANDIDATE: &str = "where Severity =~ \"Error\"";

fn col(name: &str, ty: &str) -> ResultColumn {
    ResultColumn {
        name: name.into(),
        data_type: ty.into(),
        nullable: true,
    }
}

const SERVICES: [&str; 12] = [
    "checkout",
    "payments",
    "search",
    "auth",
    "catalog",
    "orders",
    "gateway",
    "inventory",
    "billing",
    "profile",
    "shipping",
    "reviews",
];

fn event_rows(n: usize) -> Vec<Vec<CellValue>> {
    (0..n)
        .map(|i| {
            let severity = if i % 9 == 0 {
                "Error"
            } else if i % 4 == 0 {
                "Warning"
            } else {
                "Info"
            };
            vec![
                CellValue::String(format!(
                    "2026-12-0{}T{:02}:{:02}:{:02}.000Z",
                    1 + i % 7,
                    i % 24,
                    (i * 7) % 60,
                    (i * 13) % 60
                )),
                CellValue::String(SERVICES[i % SERVICES.len()].into()),
                CellValue::String(severity.into()),
                CellValue::String(format!(
                    "request {} took {} ms",
                    1000 + i,
                    20 + (i * 37) % 900
                )),
            ]
        })
        .collect()
}

/// The canned answer for a stage request or a detective probe.
pub fn outcome(dispatch: &Dispatch) -> RequestOutcome {
    match dispatch.probe {
        Some(probe) => probe_outcome(probe),
        None => stage_outcome(dispatch),
    }
}

fn text(s: &str) -> CellValue {
    CellValue::String(s.into())
}

fn long(n: i64) -> CellValue {
    CellValue::I64(n)
}

fn table(columns: &[(&str, &str)], rows: Vec<Vec<CellValue>>, server_ms: f64) -> RequestOutcome {
    RequestOutcome {
        columns: columns.iter().map(|(n, t)| col(n, t)).collect(),
        rows,
        server_ms: Some(server_ms),
        client_ms: server_ms as u128 + 110,
        ..Default::default()
    }
}

fn event(service: &str, severity: &str, message: &str) -> Vec<CellValue> {
    vec![
        text("2026-12-07T09:41:12.000Z"),
        text(service),
        text(severity),
        text(message),
    ]
}

/// The services with an `"Error"` event in the demo window: stage 3's
/// whole output, and what every later stage and the what-if original see.
const ERROR_SERVICES: [&str; 6] = [
    "checkout", "payments", "search", "auth", "orders", "billing",
];

fn error_rows() -> Vec<Vec<CellValue>> {
    ERROR_SERVICES
        .iter()
        .enumerate()
        .map(|(i, s)| event(s, "Error", &format!("request {} failed", 2000 + i)))
        .collect()
}

const EVENT_COLUMNS: [(&str, &str); 4] = [
    ("Timestamp", "datetime"),
    ("Service", "string"),
    ("Severity", "string"),
    ("Message", "string"),
];

fn probe_outcome(probe: ProbeTarget) -> RequestOutcome {
    match probe {
        // Present through the time filter, gone at the case-sensitive
        // Severity filter: the row says "error".
        ProbeTarget::LostRow { stage } if stage < 2 => table(
            &EVENT_COLUMNS,
            vec![event("checkout", "error", LOST_MESSAGE)],
            240.0 + stage as f64 * 60.0,
        ),
        ProbeTarget::LostRow { .. } => table(&EVENT_COLUMNS, Vec::new(), 310.0),
        ProbeTarget::Join { kind, .. } => join_outcome(kind),
        ProbeTarget::WhatIf { slot, .. } => {
            let mut rows = error_rows();
            if slot.side == Side::Candidate {
                rows.push(event("checkout", "error", LOST_MESSAGE));
                rows.push(event("gateway", "ERROR", "upstream reset after 30 s"));
                rows.push(event("search", "error", "index shard 4 unavailable"));
            }
            match slot.phase {
                Phase::Count => table(
                    &[("Count", "long")],
                    vec![vec![long(if slot.side == Side::Candidate {
                        ERROR_SERVICES.len() as i64 + 3
                    } else {
                        ERROR_SERVICES.len() as i64
                    })]],
                    380.0,
                ),
                Phase::Preview => table(&EVENT_COLUMNS, rows, 410.0),
            }
        }
    }
}

fn join_outcome(kind: JoinProbeKind) -> RequestOutcome {
    use JoinSide::{Left, Right};
    let count = |n: i64| table(&[("Count", "long")], vec![vec![long(n)]], 520.0);
    match kind {
        JoinProbeKind::RowCount(Left) => count(48_210),
        JoinProbeKind::RowCount(Right) => count(3_912),
        JoinProbeKind::JoinedRowCount => count(51_877),
        JoinProbeKind::KeyFrequency(Left) => table(
            &[("CustomerId", "string"), ("n", "long")],
            [
                ("c-1042", 2_311),
                ("c-2207", 1_904),
                ("c-0318", 1_377),
                ("c-5150", 988),
            ]
            .iter()
            .map(|(k, n)| vec![text(k), long(*n)])
            .collect(),
            610.0,
        ),
        JoinProbeKind::KeyFrequency(Right) => table(
            &[("CustomerId", "string"), ("n", "long")],
            [("c-1042", 3), ("c-2207", 2), ("c-0318", 2), ("c-5150", 1)]
                .iter()
                .map(|(k, n)| vec![text(k), long(*n)])
                .collect(),
            140.0,
        ),
        JoinProbeKind::NullOrEmptyKeys(side) => table(
            &[("Rows", "long"), ("NullOrEmptyKeys", "long")],
            vec![match side {
                Left => vec![long(48_210), long(377)],
                Right => vec![long(3_912), long(0)],
            }],
            450.0,
        ),
        JoinProbeKind::CaseVariants(Left) => table(
            &[("LowerKey", "string"), ("Variants", "long")],
            vec![vec![text("c-77a1"), long(2)], vec![text("c-9f00"), long(2)]],
            700.0,
        ),
        JoinProbeKind::CaseVariants(Right) => table(
            &[("LowerKey", "string"), ("Variants", "long")],
            Vec::new(),
            90.0,
        ),
        JoinProbeKind::UnmatchedSample(Left) => table(
            &[
                ("CustomerId", "string"),
                ("Amount", "real"),
                ("Region", "string"),
            ],
            vec![
                vec![text("C-77A1"), CellValue::F64(129.5), text("emea")],
                vec![text(""), CellValue::F64(18.0), text("amer")],
                vec![text("c-9F00"), CellValue::F64(64.25), text("apac")],
            ],
            830.0,
        ),
        JoinProbeKind::UnmatchedSample(Right) => table(
            &[
                ("CustomerId", "string"),
                ("Name", "string"),
                ("Active", "bool"),
            ],
            vec![vec![
                text("c-6001"),
                text("Northwind"),
                CellValue::Bool(true),
            ]],
            300.0,
        ),
    }
}

/// The canned answer for the spec example query's stages. The numbers agree
/// with each other: six `"Error"` events survive stage 3, summarize groups
/// them into six services, and top 10 keeps all six.
fn stage_outcome(dispatch: &Dispatch) -> RequestOutcome {
    let errors = ERROR_SERVICES.len() as u64;
    let counts = [12_400_118u64, 1_402_311, errors, errors, errors];
    let server = [1_840.0, 960.0, 410.0, 380.0, 120.0];
    let stage = dispatch.stage.min(4);
    if dispatch.phase == Phase::Count {
        return RequestOutcome {
            columns: vec![col("Count", "long")],
            rows: vec![vec![CellValue::I64(counts[stage] as i64)]],
            server_ms: Some(server[stage] * 0.8),
            client_ms: (server[stage] * 0.8) as u128 + 90,
            ..Default::default()
        };
    }
    let events = vec![
        col("Timestamp", "datetime"),
        col("Service", "string"),
        col("Severity", "string"),
        col("Message", "string"),
    ];
    let (columns, rows) = match stage {
        0 | 1 => (events, event_rows(200)),
        2 => (events, error_rows()),
        _ => (
            vec![col("Service", "string"), col("count_", "long")],
            ERROR_SERVICES
                .iter()
                .map(|s| vec![text(s), long(1)])
                .collect(),
        ),
    };
    RequestOutcome {
        columns,
        rows,
        server_ms: Some(server[stage]),
        client_ms: server[stage] as u128 + 140,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stage(stage: usize, phase: Phase) -> RequestOutcome {
        outcome(&Dispatch {
            generation: 1,
            stage,
            phase,
            request: String::new(),
            probe: None,
        })
    }

    fn what_if(side: Side, phase: Phase) -> RequestOutcome {
        use super::super::what_if::Slot;
        probe_outcome(ProbeTarget::WhatIf {
            stage: 2,
            slot: Slot { side, phase },
        })
    }

    /// Docs screenshots come from this data: its numbers must agree.
    #[test]
    fn demo_numbers_agree_with_each_other() {
        let rows = |o: RequestOutcome| o.rows.len();
        let count = |o: RequestOutcome| match o.rows[0][0] {
            CellValue::I64(n) => n as usize,
            _ => panic!("count expected"),
        };
        let filtered = rows(stage(2, Phase::Preview));
        assert!(filtered < 200, "an under-the-cap preview reads as exact");
        assert_eq!(count(stage(2, Phase::Count)), filtered);
        // summarize by Service can't make more groups than input rows.
        assert!(rows(stage(3, Phase::Preview)) <= filtered);
        assert!(rows(stage(4, Phase::Preview)) <= rows(stage(3, Phase::Preview)));
        // The what-if original is stage 3 as it is.
        assert_eq!(rows(what_if(Side::Original, Phase::Preview)), filtered);
        assert_eq!(count(what_if(Side::Original, Phase::Count)), filtered);
        assert_eq!(
            count(what_if(Side::Candidate, Phase::Count)),
            rows(what_if(Side::Candidate, Phase::Preview))
        );
    }
}
