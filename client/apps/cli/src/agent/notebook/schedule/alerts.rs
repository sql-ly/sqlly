//! Alert rules for scheduled runs, the pure decision of what to send, and
//! the thin delivery shell-outs.
//!
//! A run produces signals (a failure, a failed check, a KPI past its
//! threshold, incomplete data). Each signal has a key; the job's state file
//! remembers which keys are firing, so an alert goes out only when a key
//! starts firing (and, optionally, a recovery note when it stops), never
//! on every run. During quiet hours only critical alerts go out; others
//! wait and are sent at the first run after quiet hours if still firing.
//!
//! Checks and KPIs computed from incomplete data (a capped, sampled or
//! partial input) never alert unless the job opts in, and checks whose
//! input failed are blocked, so they never alert either: only the failure
//! itself does.
//!
//! Email is not offered: it would need an SMTP client that is not one of
//! the vetted dependencies. Point a webhook at your mail or chat service
//! instead.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlly_services::analytics::kpi::KpiStatus;
use sqlly_services::delivery::{desktop, webhook};
pub use sqlly_services::jobs::alerts::{
    AlertConfig, AlertState, Notification, QuietHours, Severity, Signal, decide,
};

use crate::agent::notebook::records::RunDetails;
use crate::agent::notebook::runner::RunSummary;

/// What this run's results say, per the job's rules. Titles carry cell
/// names and counts only: never values, SQL or connection details.
pub fn signals(summary: &RunSummary, details: &RunDetails, config: &AlertConfig) -> Vec<Signal> {
    let mut out = Vec::new();
    if config.on_failure && summary.has_errors() {
        let mut cells: Vec<&str> = summary
            .failed
            .iter()
            .chain(&summary.blocked)
            .chain(&summary.canceled)
            .map(String::as_str)
            .collect();
        cells.truncate(10);
        out.push(Signal {
            key: "failure".into(),
            severity: Severity::Critical,
            title: format!("cells did not run: {}", cells.join(", ")),
        });
    }
    if config.on_assertion {
        for (cell, outcomes) in &details.assertions {
            let failing: Vec<&Value> = outcomes
                .as_array()
                .into_iter()
                .flatten()
                .filter(|o| o.get("status").and_then(Value::as_str) == Some("fail"))
                .filter(|o| {
                    config.include_incomplete
                        || !o
                            .pointer("/evidence/partial")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                })
                .collect();
            if !failing.is_empty() {
                let names: Vec<&str> = failing
                    .iter()
                    .filter_map(|o| o.get("name").and_then(Value::as_str))
                    .collect();
                out.push(Signal {
                    key: format!("assertion:{cell}"),
                    severity: Severity::Warning,
                    title: format!(
                        "{cell}: {} check(s) failed ({})",
                        failing.len(),
                        names.join(", ")
                    ),
                });
            }
        }
    }
    if config.on_kpi {
        for kpi in &summary.kpis {
            if kpi.inconclusive && !config.include_incomplete {
                continue;
            }
            let severity = match kpi.status {
                KpiStatus::Critical => Severity::Critical,
                KpiStatus::Warning => Severity::Warning,
                _ => continue,
            };
            out.push(Signal {
                key: format!("kpi:{}", kpi.cell),
                severity,
                title: format!(
                    "{} is {}",
                    kpi.cell,
                    if severity == Severity::Critical {
                        "critical"
                    } else {
                        "in warning"
                    }
                ),
            });
        }
    }
    if config.on_incomplete {
        for cell in &summary.incomplete {
            out.push(Signal {
                key: format!("incomplete:{cell}"),
                severity: Severity::Warning,
                title: format!("{cell} returned incomplete data"),
            });
        }
    }
    out
}

// ---- delivery -----------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NotifyTarget {
    Desktop,
    /// A webhook as given on the command line. Never written to disk:
    /// saving a job moves the URL into the credential store.
    Webhook {
        url: String,
    },
    /// A webhook whose URL (often carrying a token) is kept in the OS
    /// credential store under [`WEBHOOK_SERVICE`] and `account`.
    StoredWebhook {
        account: String,
    },
}

/// Credential-store service holding scheduled jobs' webhook URLs.
pub const WEBHOOK_SERVICE: &str = "SQLLY.notebook-schedule";

/// Credential-store account for the `index`th webhook of `job_id`.
pub fn webhook_account(job_id: &str, index: usize) -> String {
    match index {
        0 => format!("webhook.{job_id}"),
        n => format!("webhook.{job_id}.{n}"),
    }
}

/// Move `target`'s URL into the credential store; other targets as is.
pub fn store_webhook(target: &NotifyTarget, account: String) -> Result<NotifyTarget, String> {
    let NotifyTarget::Webhook { url } = target else {
        return Ok(target.clone());
    };
    keyring::Entry::new(WEBHOOK_SERVICE, &account)
        .and_then(|entry| entry.set_password(url))
        .map_err(|e| format!("cannot keep the webhook URL in the system credential store: {e}"))?;
    Ok(NotifyTarget::StoredWebhook { account })
}

/// Remove a stored webhook URL (the job was removed).
pub fn forget_webhook(target: &NotifyTarget) {
    if let NotifyTarget::StoredWebhook { account } = target
        && let Ok(entry) = keyring::Entry::new(WEBHOOK_SERVICE, account)
    {
        let _ = entry.delete_credential();
    }
}

/// The URL a webhook target posts to.
pub fn webhook_url(target: &NotifyTarget) -> Result<Option<String>, String> {
    match target {
        NotifyTarget::Desktop => Ok(None),
        NotifyTarget::Webhook { url } => Ok(Some(url.clone())),
        NotifyTarget::StoredWebhook { account } => keyring::Entry::new(WEBHOOK_SERVICE, account)
            .and_then(|entry| entry.get_password())
            .map(Some)
            .map_err(|e| {
                format!("the webhook URL for {account} is not in the credential store: {e}")
            }),
    }
}

impl NotifyTarget {
    /// `desktop` or `webhook:https://…`.
    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        if text.eq_ignore_ascii_case("desktop") {
            return Ok(NotifyTarget::Desktop);
        }
        if let Some(url) = text
            .strip_prefix("webhook:")
            .or_else(|| text.strip_prefix("webhook="))
        {
            validate_webhook(url)?;
            return Ok(NotifyTarget::Webhook {
                url: url.to_string(),
            });
        }
        if text.starts_with("email") {
            return Err(
                "email alerts are not built in; send a webhook to your mail or chat service".into(),
            );
        }
        Err(format!(
            "unknown --notify target '{text}' (use desktop or webhook:https://…)"
        ))
    }
}

/// Webhooks must be HTTPS and carry no credentials in the URL.
pub fn validate_webhook(url: &str) -> Result<(), String> {
    let parsed = reqwest::Url::parse(url).map_err(|e| format!("invalid webhook URL: {e}"))?;
    if parsed.scheme() != "https" {
        return Err("webhook URLs must use https".into());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(
            "put webhook credentials in a header-free secret URL path, not user:password@".into(),
        );
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err("the webhook URL has no host".into());
    }
    Ok(())
}

/// The JSON a webhook receives. Names and counts only.
pub fn webhook_payload(
    job_id: &str,
    notebook_title: &str,
    run_id: Option<&str>,
    notifications: &[Notification],
) -> Value {
    json!({
        "source": "sqlly-notebook",
        "job": job_id,
        "notebook": notebook_title,
        "run_id": run_id,
        "alerts": notifications,
    })
}

/// Send `notifications` to every target. Delivery problems are returned
/// as warnings; they never fail the run.
pub async fn deliver(
    targets: &[NotifyTarget],
    job_id: &str,
    notebook_title: &str,
    run_id: Option<&str>,
    notifications: &[Notification],
) -> Vec<String> {
    let mut warnings = Vec::new();
    if notifications.is_empty() {
        return warnings;
    }
    for target in targets {
        match target {
            NotifyTarget::Desktop => {
                let body: Vec<&str> = notifications.iter().map(|n| n.title.as_str()).collect();
                let title = format!("SQLLY: {notebook_title}");
                if let Err(warning) = desktop::notify(&title, &body.join("\n")).await {
                    warnings.push(warning);
                }
            }
            NotifyTarget::Webhook { .. } | NotifyTarget::StoredWebhook { .. } => {
                let url = match webhook_url(target) {
                    Ok(Some(url)) => url,
                    Ok(None) => continue,
                    Err(e) => {
                        warnings.push(e);
                        continue;
                    }
                };
                let url = url.as_str();
                if let Err(e) = validate_webhook(url) {
                    warnings.push(e);
                    continue;
                }
                let payload = webhook_payload(job_id, notebook_title, run_id, notifications);
                // Notebook webhooks were always allowed to name an internal
                // host, and saved schedules rely on it.
                if let Err(e) = webhook::post_json(url, &payload, true).await {
                    warnings.push(format!("webhook: {e}"));
                }
            }
        }
    }
    warnings
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::notebook::runner::KpiLine;
    use sqlly_services::jobs::alerts::NotificationKind;

    fn details_with(outcome: Value) -> RunDetails {
        let mut details = RunDetails::default();
        details.assertions.insert("checks".into(), json!([outcome]));
        details
    }

    #[test]
    fn incomplete_data_never_alerts_without_opting_in() {
        let config = AlertConfig::default();
        let summary = RunSummary::default();
        let partial = details_with(
            json!({"name": "unique", "status": "fail", "evidence": {"partial": true}}),
        );
        assert!(signals(&summary, &partial, &config).is_empty());
        let opted = AlertConfig {
            include_incomplete: true,
            ..AlertConfig::default()
        };
        assert_eq!(signals(&summary, &partial, &opted).len(), 1);
        // Inconclusive checks never alert.
        let inconclusive = details_with(json!({"name": "unique", "status": "inconclusive"}));
        assert!(signals(&summary, &inconclusive, &opted).is_empty());
        // Incomplete outputs alert only with on_incomplete.
        let mut cut = RunSummary::default();
        cut.incomplete.push("orders".into());
        assert!(signals(&cut, &RunDetails::default(), &config).is_empty());
        let on = AlertConfig {
            on_incomplete: true,
            ..AlertConfig::default()
        };
        assert_eq!(
            signals(&cut, &RunDetails::default(), &on)[0].key,
            "incomplete:orders"
        );
    }

    #[test]
    fn failures_and_kpi_thresholds_signal() {
        let config = AlertConfig::default();
        let mut summary = RunSummary::default();
        summary.failed.push("orders".into());
        summary.kpis.push(KpiLine {
            cell: "revenue".into(),
            status: KpiStatus::Critical,
            value: Some(1.0),
            inconclusive: false,
        });
        summary.kpis.push(KpiLine {
            cell: "margin".into(),
            status: KpiStatus::Unknown,
            value: None,
            inconclusive: true,
        });
        let found = signals(&summary, &RunDetails::default(), &config);
        let keys: Vec<&str> = found.iter().map(|s| s.key.as_str()).collect();
        assert_eq!(keys, ["failure", "kpi:revenue"]);
        let off = AlertConfig {
            on_failure: false,
            on_kpi: false,
            ..AlertConfig::default()
        };
        assert!(signals(&summary, &RunDetails::default(), &off).is_empty());
    }

    #[test]
    fn targets_and_webhooks_are_checked() {
        assert_eq!(
            NotifyTarget::parse("desktop").unwrap(),
            NotifyTarget::Desktop
        );
        assert!(matches!(
            NotifyTarget::parse("webhook:https://hooks.example.com/x").unwrap(),
            NotifyTarget::Webhook { .. }
        ));
        for bad in [
            "webhook:http://hooks.example.com/x",
            "webhook:https://user:pw@hooks.example.com/x",
            "webhook:nonsense",
            "email:me@example.com",
            "pager",
        ] {
            assert!(NotifyTarget::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn webhook_payload_carries_names_not_values() {
        let payload = webhook_payload(
            "j_1",
            "Revenue",
            Some("r_1"),
            &[Notification {
                key: "failure".into(),
                kind: NotificationKind::Firing,
                severity: Severity::Critical,
                title: "cells did not run: orders".into(),
            }],
        );
        assert_eq!(payload["alerts"][0]["severity"], "critical");
        assert_eq!(payload["job"], "j_1");
        let mut keys: Vec<&String> = payload.as_object().unwrap().keys().collect();
        keys.sort();
        assert_eq!(keys, ["alerts", "job", "notebook", "run_id", "source"]);
    }
}
