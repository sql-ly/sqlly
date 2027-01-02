//! The one way to a run that writes: the guard, the audit trail, the run, and
//! the receipt kept on this computer.

use std::path::Path;

use sha2::{Digest as _, Sha256};
use sqlly_core::DisplayMessage;
use tokio_util::sync::CancellationToken;

use super::guard::{Safety, guard};
use super::plan::SyncPlan;
use super::profiles::write_whole;
use super::receipt::Receipt;
use super::run::{Ends, OnStep, SyncError, apply};
use super::say;
use crate::audit_trail::{AuditAction, AuditEntry, record};
use crate::datacompare::proof::canon::hex;
use crate::transfer::sink::open_sink;

/// What the person agreed to.
#[derive(Debug, Clone, Default)]
pub struct Consent {
    /// The target's name, typed; needed where nothing says what the target is.
    pub typed_name: String,
    /// Rows the run may remove.
    pub removals: u64,
}

pub struct Went {
    pub receipt: Receipt,
    /// Something that did not work beside the run itself.
    pub warnings: Vec<DisplayMessage>,
}

/// An error means the target was not touched.
pub async fn go(
    plan: &SyncPlan,
    ends: &Ends,
    safety: Safety,
    consent: &Consent,
    (produced_by, keep_in): (&str, Option<&Path>),
    cancel: &CancellationToken,
    on: &OnStep,
) -> Result<Went, SyncError> {
    let target = &ends.target.profile;
    let guard = guard(target, safety);
    if !guard.is_open(target, &consent.typed_name) {
        // Refused either way; the trail only says that it was tried.
        let _ = record(entry(AuditAction::Refusal, plan, ends, None, ""));
        return Err(SyncError::Refused(vec![guard.why]));
    }
    let mut warnings = Vec::new();
    let mut sink = open_sink(target)
        .await
        .map_err(|error| SyncError::Write(error.to_string()))?;
    let mut audited = record(entry(AuditAction::Approval, plan, ends, None, "")).is_ok();
    let mut receipt = apply(plan, ends, &mut sink, consent.removals, cancel, on).await?;
    receipt.produced_by = produced_by.to_string();
    if let Some(report) = &mut receipt.proof {
        report.produced_by = produced_by.to_string();
    }
    if let Some(dir) = keep_in {
        let name = format!(
            "{}-{}.json",
            receipt.started_at.replace(':', "-"),
            uuid::Uuid::new_v4().simple()
        );
        if let Err(error) = write_whole(&dir.join(name), &receipt.to_json()) {
            warnings.push(say(
                "services.sync.receipt_not_kept",
                "The receipt could not be kept on this computer: {reason}",
                &[("reason", &error.to_string())],
            ));
        }
    }
    let rows = receipt
        .tables
        .iter()
        .filter(|t| t.saved)
        .map(|t| t.added + t.changed + t.removed)
        .sum();
    // With the receipt's digest, a receipt changed later can be told from it.
    let seal = format!("receipt {}: ", receipt.digest());
    audited &= record(entry(AuditAction::Query, plan, ends, Some(rows), &seal)).is_ok();
    if !audited {
        warnings.push(say(
            "services.sync.not_audited",
            "This run could not be written to the audit trail.",
            &[],
        ));
    }
    Ok(Went { receipt, warnings })
}

fn entry(
    action: AuditAction,
    plan: &SyncPlan,
    ends: &Ends,
    rows: Option<u64>,
    seal: &str,
) -> AuditEntry {
    let target = &ends.target.profile;
    let actor = ["USER", "USERNAME"]
        .iter()
        .find_map(|name| std::env::var(name).ok())
        .unwrap_or_default();
    AuditEntry {
        at: chrono::Utc::now(),
        action,
        actor,
        connection_id: Some(target.id.0),
        connection_name: Some(target.name.clone()),
        database: target.database.clone(),
        // The plan, not its text: a query or a fixed mask may hold a value.
        sql_sha256: Some(hex(&Sha256::digest(plan.to_json().as_bytes()))),
        sql_redacted: None,
        rows,
        subject: Some(format!(
            "{seal}sync {} from {}",
            plan.tables
                .iter()
                .map(|t| t.target.to_string())
                .collect::<Vec<_>>()
                .join(", "),
            plan.source.connection
        )),
        reason: None,
    }
}
