//! A comparison as text, JSON and the Markdown of a notification.

use std::fmt::Write as _;

use serde_json::{Value, json};
use sqlly_lang::DisplayMessage;

use super::check::engine::Version;
use super::check::render::plain;
use super::collect::never_read;
use super::compare::{Comparison, Drift, DriftKind, Outcome};
use crate::admin::schema_risk::Risk;

fn word(drift: &Drift) -> &'static str {
    match drift.kind {
        DriftKind::Missing => "missing",
        DriftKind::Extra => "extra",
        DriftKind::Changed => "changed",
        DriftKind::Unproven => "not proven",
    }
}

fn risk_id(risk: Risk) -> &'static str {
    match risk {
        Risk::DataLoss => "data_loss",
        Risk::Breaking => "breaking",
        Risk::Review => "review",
        Risk::Unknown => "unknown",
        Risk::Safe => "safe",
        Risk::Cosmetic => "cosmetic",
    }
}

pub fn headline(comparison: &Comparison) -> String {
    match comparison.outcome() {
        Outcome::InSync => format!(
            "The database matches its baseline ({} objects compared)",
            comparison.compared
        ),
        Outcome::NotProven => {
            "No drift was found, but not everything could be compared".to_string()
        }
        Outcome::Drifted => format!(
            "The database has drifted: {} missing, {} extra, {} changed, {} not proven",
            comparison.count(DriftKind::Missing),
            comparison.count(DriftKind::Extra),
            comparison.count(DriftKind::Changed),
            comparison.count(DriftKind::Unproven),
        ),
    }
}

fn limits(comparison: &Comparison) -> Vec<String> {
    let mut out: Vec<String> = comparison.limits.iter().map(|l| l.to_string()).collect();
    out.extend(
        comparison
            .not_compared
            .iter()
            .map(|(kind, why)| format!("{kind} not compared: {why}")),
    );
    out
}

/// Two major versions may write the same definition differently.
pub fn version_note(comparison: &Comparison) -> Option<DisplayMessage> {
    let (then, now) = (
        comparison.baseline_version.as_deref()?,
        comparison.live_version.as_deref()?,
    );
    let other = Version::parse(then)?.major != Version::parse(now)?.major;
    (other && !comparison.drifts.is_empty()).then(|| {
        DisplayMessage::new(
            "workbench.drift.version_note",
            format!(
                "The baseline is from server version {then} and this server runs {now}. The two may write the same definition differently."
            ),
        )
        .with_arg("then", then)
        .with_arg("now", now)
    })
}

pub fn text(comparison: &Comparison) -> String {
    let mut out = format!("{}\n", headline(comparison));
    for drift in &comparison.drifts {
        let object = drift.object();
        let _ = writeln!(
            out,
            "  {:<10} {} {}",
            word(drift),
            object.kind.to_lowercase(),
            plain(&object.full_name())
        );
        let detail = drift.detail();
        if !detail.is_empty() {
            let _ = writeln!(out, "             - {}", plain(&detail));
        }
    }
    for limit in limits(comparison)
        .into_iter()
        .chain(version_note(comparison).map(DisplayMessage::into_fallback))
    {
        let _ = writeln!(out, "{}", plain(&limit));
    }
    let _ = writeln!(out, "Never compared: {}.", never_read(comparison.engine));
    out
}

pub fn json(comparison: &Comparison) -> Value {
    json!({
        "outcome": match comparison.outcome() {
            Outcome::InSync => "in_sync",
            Outcome::Drifted => "drifted",
            Outcome::NotProven => "not_proven",
        },
        "engine": comparison.engine.display_name(),
        "baseline_server_version": comparison.baseline_version,
        "server_version": comparison.live_version,
        "compared": comparison.compared,
        "fingerprint": comparison.fingerprint(),
        "drifts": comparison.drifts.iter().map(|d| {
            let object = d.object();
            json!({
                "status": d.kind.id(),
                "kind": object.kind,
                "name": object.full_name(),
                "restore_risk": risk_id(d.risk),
                "detail": d.detail(),
                "baseline_definition": d.baseline.as_ref().map(|o| o.text()),
                "live_definition": d.live.as_ref().map(|o| o.text()),
            })
        }).collect::<Vec<_>>(),
        "limits": limits(comparison),
        "version_note": version_note(comparison).map(DisplayMessage::into_fallback),
        "never_compared": never_read(comparison.engine).into_fallback(),
    })
}

/// Differences a notification lists before it says how many more there are.
const LISTED: usize = 20;

pub fn markdown(comparison: &Comparison) -> String {
    let mut out = format!("{}\n", headline(comparison));
    if !comparison.drifts.is_empty() {
        out.push('\n');
    }
    for drift in comparison.drifts.iter().take(LISTED) {
        let object = drift.object();
        // Inside a code span only a backtick can end it.
        let name = object.full_name().replace(['`', '\n', '\r'], "'");
        let _ = writeln!(
            out,
            "- {}: {} `{name}`",
            word(drift),
            object.kind.to_lowercase()
        );
    }
    if comparison.drifts.len() > LISTED {
        let _ = writeln!(out, "- and {} more", comparison.drifts.len() - LISTED);
    }
    for limit in limits(comparison) {
        let _ = writeln!(out, "\n{limit}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::baseline::{Baseline, BaselineObject};
    use super::super::compare::compare;
    use super::*;
    use sqlly_lang::sqlmodel::DatabaseType;

    fn many(count: usize, complete: bool) -> Comparison {
        let baseline = Baseline {
            kinds: vec!["VIEW".into()],
            objects: (0..count)
                .map(|i| BaselineObject {
                    kind: "VIEW".into(),
                    name: format!("v`{i}"),
                    ..BaselineObject::default()
                })
                .collect(),
            ..Baseline::empty(DatabaseType::Postgres)
        };
        let live = Baseline {
            objects: Vec::new(),
            complete,
            incomplete_reason: "limited login".into(),
            ..baseline.clone()
        };
        compare(&baseline, &live).unwrap()
    }

    #[test]
    fn a_long_list_is_cut_and_counted() {
        let text = markdown(&many(LISTED + 3, true));
        assert!(text.contains("- and 3 more"));
        assert!(text.contains("23 missing"));
        assert!(!text.contains("v`"));
    }

    #[test]
    fn text_keeps_a_name_on_its_line_and_says_what_was_left_out() {
        let mut found = many(1, true);
        found.drifts[0].baseline.as_mut().unwrap().name = "a\n::stop-commands::x".into();
        found.baseline_version = Some("15.4".into());
        found.live_version = Some("16.1".into());
        let text = text(&found);
        assert!(!text.lines().any(|l| l.trim_start().starts_with("::")));
        assert!(text.contains("Never compared: sequences"));
        assert!(text.contains("15.4 and this server runs 16.1"));
    }

    #[test]
    fn hidden_objects_are_never_called_missing() {
        let hidden = many(2, false);
        assert!(text(&hidden).contains("limited login"));
        assert!(!text(&hidden).contains("missing "));
        assert_eq!(json(&hidden)["outcome"], "not_proven");
        assert_eq!(json(&hidden)["drifts"][0]["status"], "unproven");
    }

    #[test]
    fn nothing_compared_is_never_called_a_match() {
        let nothing = many(0, true);
        assert!(!headline(&nothing).contains("matches"));
        assert!(!text(&nothing).contains("matches"));
        assert!(!markdown(&nothing).contains("matches"));
        assert_eq!(json(&nothing)["outcome"], "not_proven");
    }
}
