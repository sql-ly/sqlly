//! What a run did and what the comparison after it proves. The answer is
//! worked out from the evidence each time, so a receipt cannot claim more
//! than it holds.

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use sqlly_core::DisplayMessage;

use super::plan::{Mode, SyncPlan, SyncTable};
use super::run::SyncError;
use super::say;
use crate::datacompare::proof::canon::hex;
use crate::datacompare::proof::digest::RangeChecksum;
use crate::datacompare::proof::doubt::DoubtAbout;
use crate::datacompare::proof::report::{Report, TableReport, Verdict};
use crate::datacompare::proof::run::now;

pub const RECEIPT_VERSION: u32 = 1;

/// Rows of one table.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Wrote {
    pub source: String,
    pub target: String,
    pub read: u64,
    pub added: u64,
    pub changed: u64,
    pub removed: u64,
    pub unchanged: u64,
    /// Only on the target, and left there.
    pub kept: u64,
    /// Whether the transaction with these rows was committed.
    pub saved: bool,
    /// Over the compared columns of every source row that was read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_checksum: Option<RangeChecksum>,
}

/// What the run left on the target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Stopped before the first row.
    Nothing,
    RolledBack,
    Saved,
    /// Some rows are there and some are not.
    Part,
    /// The answer to a commit or rollback never came.
    Unknown,
}

impl State {
    pub fn message(self) -> DisplayMessage {
        match self {
            Self::Nothing => say("services.sync.state_nothing", "No rows were written.", &[]),
            Self::RolledBack => say(
                "services.sync.state_rolled_back",
                "Every row was rolled back. The target's rows are as they were.",
                &[],
            ),
            Self::Saved => say("services.sync.state_saved", "Every row was saved.", &[]),
            Self::Part => say(
                "services.sync.state_part",
                "Some rows were saved and some were not. Running the sync again finishes it.",
                &[],
            ),
            Self::Unknown => say(
                "services.sync.state_unknown",
                "The connection ended before the target confirmed. Check again to see what it holds.",
                &[],
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub version: u32,
    /// The app and its version, which only the caller knows.
    pub produced_by: String,
    /// Digest of everything else, in the file only. It shows a careless or
    /// partial edit; it is no signature, since anyone can work it out again.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub seal: String,
    pub plan: SyncPlan,
    pub started_at: String,
    pub finished_at: String,
    pub state: State,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Stopped by the person, not by a fault.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancelled: bool,
    /// The target was locked from before it was read until the run ended.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub locked: bool,
    /// Tables created before the copy.
    #[serde(default)]
    pub made: Vec<String>,
    pub tables: Vec<Wrote>,
    /// What could not be done after the rows were saved.
    #[serde(default)]
    pub notes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proof: Option<Report>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_proof: Option<TableReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proof_error: Option<String>,
}

/// What is proven about one table, or about all of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Judged {
    Matches,
    /// Everything compared matches, and here is what that leaves open.
    MatchesExcept {
        /// Rows only the target has, which Merge keeps.
        kept: u64,
        /// Target columns, or source columns with no place on the target.
        uncompared: Vec<String>,
        /// Values the plan's tolerances changed before they were compared.
        tolerated: u64,
    },
    Different {
        missing: u64,
        changed: u64,
        extra: u64,
    },
    NotProven,
}

impl Judged {
    pub fn message(&self) -> DisplayMessage {
        match self {
            Self::Matches => say(
                "services.sync.judged_matches",
                "Matches: every row and every column was compared.",
                &[],
            ),
            Self::MatchesExcept {
                kept,
                uncompared,
                tolerated,
            } if *tolerated > 0 => {
                let names = if uncompared.is_empty() {
                    "-".to_string()
                } else {
                    uncompared.join(", ")
                };
                say(
                    "services.sync.judged_tolerated",
                    "No difference beyond what the plan tolerates: {value_count} values were rounded or adjusted before they were compared, and may differ. Not compared: {column_names}. Rows only on the target: {kept_count}.",
                    &[
                        ("value_count", &tolerated.to_string()),
                        ("column_names", &names),
                        ("kept_count", &kept.to_string()),
                    ],
                )
            }
            Self::MatchesExcept {
                kept, uncompared, ..
            } if uncompared.is_empty() => say(
                "services.sync.judged_kept",
                "Every source row is on the target. {kept_count} rows only the target has were kept.",
                &[("kept_count", &kept.to_string())],
            ),
            Self::MatchesExcept {
                kept, uncompared, ..
            } => say(
                "services.sync.judged_uncompared",
                "No difference in what was compared. Not compared: {column_names}. Rows only on the target: {kept_count}.",
                &[
                    ("column_names", &uncompared.join(", ")),
                    ("kept_count", &kept.to_string()),
                ],
            ),
            Self::Different {
                missing,
                changed,
                extra,
            } => say(
                "services.sync.judged_different",
                "Different: {missing_count} rows missing, {changed_count} changed, {extra_count} only on the target.",
                &[
                    ("missing_count", &missing.to_string()),
                    ("changed_count", &changed.to_string()),
                    ("extra_count", &extra.to_string()),
                ],
            ),
            Self::NotProven => say(
                "services.sync.judged_not_proven",
                "Not proven: the comparison could not settle it.",
                &[],
            ),
        }
    }
}

/// What the check's evidence says, given what the plan meant to leave.
pub fn judge(table: &SyncTable, report: &TableReport) -> Judged {
    let tolerated: u64 = report.columns.iter().map(|c| c.tolerated).sum();
    match report.decide() {
        Verdict::Matched if tolerated == 0 => return Judged::Matches,
        Verdict::Matched => {
            return Judged::MatchesExcept {
                kept: 0,
                uncompared: Vec::new(),
                tolerated,
            };
        }
        Verdict::Different | Verdict::NotChecked => {}
        Verdict::NotComparable => return Judged::NotProven,
    }
    // Take out what was left on purpose, and ask the same question again.
    let mut rest = report.clone();
    let mut uncompared = std::mem::take(&mut rest.skipped_target_columns);
    for column in std::mem::take(&mut rest.skipped_source_columns) {
        let known = |name: &String| name.eq_ignore_ascii_case(&column);
        if !uncompared.iter().any(known) {
            uncompared.push(column);
        }
    }
    let mut kept = 0;
    if table.mode == Mode::Merge && report.counts.extra > 0 {
        kept = report.counts.extra;
        rest.counts.extra = 0;
        rest.target_rows = rest.target_rows.and_then(|rows| rows.checked_sub(kept));
        // Totals over all target rows cannot agree with the source's.
        for column in &mut rest.columns {
            column.source_totals = None;
            column.target_totals = None;
        }
    }
    if rest.decide() == Verdict::Matched {
        return Judged::MatchesExcept {
            kept,
            uncompared,
            tolerated,
        };
    }
    if report.decide() == Verdict::Different {
        return Judged::Different {
            missing: report.counts.missing,
            changed: report.counts.changed,
            extra: report.counts.extra,
        };
    }
    Judged::NotProven
}

impl Receipt {
    pub(super) fn stop(&mut self, error: &SyncError) {
        self.error = Some(error.to_string());
        self.cancelled = error.is_cancelled();
        self.finished_at = now();
    }

    pub fn table_report(&self, table: &SyncTable) -> Option<&TableReport> {
        if self.plan.query.is_some() {
            return self.query_proof.as_ref();
        }
        self.proof.as_ref()?.tables.iter().find(|report| {
            report.source.as_ref() == Some(&table.source)
                && report.target.as_ref() == Some(&table.target)
        })
    }

    pub fn judge_table(&self, table: &SyncTable) -> Judged {
        let Some(report) = self.table_report(table) else {
            return Judged::NotProven;
        };
        judge(table, report)
    }

    /// The weakest answer of any table.
    pub fn judge(&self) -> Judged {
        let all: Vec<Judged> = self
            .plan
            .tables
            .iter()
            .map(|table| self.judge_table(table))
            .collect();
        let mut total = (0, 0, 0);
        for one in &all {
            if let Judged::Different {
                missing,
                changed,
                extra,
            } = one
            {
                total = (total.0 + missing, total.1 + changed, total.2 + extra);
            }
        }
        if all.iter().any(|j| matches!(j, Judged::Different { .. })) {
            return Judged::Different {
                missing: total.0,
                changed: total.1,
                extra: total.2,
            };
        }
        // Tables the login cannot see do not matter: the plan names its own.
        let doubted = self.proof.as_ref().is_some_and(|report| {
            report.cancelled
                || report
                    .doubts
                    .iter()
                    .any(|d| !d.accepted && d.about != DoubtAbout::MissingTables)
        });
        if doubted || all.is_empty() || all.contains(&Judged::NotProven) {
            return Judged::NotProven;
        }
        let mut open = (0, Vec::new(), 0);
        for (one, table) in all.iter().zip(&self.plan.tables) {
            if let Judged::MatchesExcept {
                kept,
                uncompared,
                tolerated,
            } = one
            {
                open.0 += kept;
                open.2 += tolerated;
                let named = uncompared.iter().map(|c| format!("{}.{c}", table.target));
                open.1.extend(named);
            }
        }
        if all.iter().all(|j| *j == Judged::Matches) {
            Judged::Matches
        } else {
            Judged::MatchesExcept {
                kept: open.0,
                uncompared: open.1,
                tolerated: open.2,
            }
        }
    }

    /// SHA-256 of the receipt without its seal.
    pub fn digest(&self) -> String {
        let mut open = self.clone();
        open.seal.clear();
        let bytes = serde_json::to_vec(&open).expect("receipts serialize");
        hex(&Sha256::digest(bytes))
    }

    /// As it goes into a file.
    pub fn sealed(&self) -> Self {
        Self {
            seal: self.digest(),
            ..self.clone()
        }
    }

    pub fn to_json(&self) -> String {
        let mut text = serde_json::to_string_pretty(&self.sealed()).expect("receipts serialize");
        text.push('\n');
        text
    }

    /// Read a receipt, refusing one that does not fit its seal, or whose
    /// results do not follow from its counts.
    pub fn from_json(text: &str) -> Result<Self, DisplayMessage> {
        let unreadable = |reason: &str| {
            say(
                "services.sync.receipt_unreadable",
                "This is not a sync receipt, or it was changed: {reason}",
                &[("reason", reason)],
            )
        };
        let mut receipt: Self =
            serde_json::from_str(text).map_err(|error| unreadable(&error.to_string()))?;
        if receipt.version != RECEIPT_VERSION {
            return Err(unreadable(&format!("version {}", receipt.version)));
        }
        if std::mem::take(&mut receipt.seal) != receipt.digest() {
            return Err(unreadable("seal"));
        }
        receipt.plan.validate()?;
        if let Some(report) = &receipt.proof {
            Report::from_json(&report.to_json()).map_err(|error| unreadable(&error))?;
        }
        if receipt
            .query_proof
            .as_ref()
            .is_some_and(|report| report.verdict != report.decide())
        {
            return Err(unreadable("verdict"));
        }
        Ok(receipt)
    }

    /// The receipt in English, for a terminal.
    pub fn text(&self) -> String {
        let mut lines = vec![
            format!(
                "{} -> {}",
                self.plan.source.connection, self.plan.target.connection
            ),
            format!("Started {}, finished {}", self.started_at, self.finished_at),
            self.state.message().to_string(),
        ];
        lines.extend(self.lock_message().map(|m| m.to_string()));
        if let Some(error) = &self.error {
            lines.push(format!("Stopped by: {error}"));
        }
        for name in &self.made {
            lines.push(format!("Created {name}"));
        }
        for wrote in &self.tables {
            let undone = if wrote.saved { "" } else { " (not saved)" };
            lines.push(format!(
                "{}: {} read, {} added, {} changed, {} removed, {} unchanged, {} kept{undone}",
                wrote.target,
                wrote.read,
                wrote.added,
                wrote.changed,
                wrote.removed,
                wrote.unchanged,
                wrote.kept
            ));
        }
        for note in &self.notes {
            lines.push(format!("Automatic numbers not moved: {note}"));
        }
        if self.is_compared() {
            for table in &self.plan.tables {
                lines.push(format!(
                    "{}: {}",
                    table.target,
                    self.judge_table(table).message()
                ));
            }
            lines.push("Keys, indexes and constraints were not compared.".into());
        } else {
            lines.push("The two sides were not compared.".into());
        }
        if let Some(error) = &self.proof_error {
            lines.push(format!("The comparison stopped: {error}"));
        }
        lines.join("\n")
    }

    /// Whether others could write to the target during the run. Of no
    /// interest where no row was written.
    pub fn lock_message(&self) -> Option<DisplayMessage> {
        if self.locked {
            return Some(say(
                "services.sync.receipt_locked",
                "The target was locked against other writers from before its rows were read until the run ended.",
                &[],
            ));
        }
        (self.state != State::Nothing).then(|| {
            say(
                "services.sync.receipt_not_locked",
                "The target was not locked. Rows that someone else changed there during the run may have been overwritten or deleted.",
                &[],
            )
        })
    }

    pub fn is_compared(&self) -> bool {
        self.proof.is_some() || self.query_proof.is_some()
    }
}
