//! The result of a run and the one place that decides what it proves.

use serde::{Deserialize, Serialize};

use super::digest::DiffCounts;
use super::doubt::{Doubt, DoubtAbout};
use super::hints::Hint;
use super::plan::{LeftOutReason, TableName};
use super::rules::{Conversion, Incomparable, Kind, Tolerances};
use super::structure::Finding;

pub const REPORT_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Matched,
    Different,
    NotComparable,
    NotChecked,
}

impl Verdict {
    pub const ALL: [Self; 4] = [
        Self::Matched,
        Self::Different,
        Self::NotComparable,
        Self::NotChecked,
    ];
}

/// Whether a side was seen changing while it was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Activity {
    /// The server's own change counter did not move.
    Quiet,
    /// Nobody could watch, so all of it was read a second time, after the
    /// first reading was complete, and was the same.
    SameTwice,
    Changed,
    /// The server offers no counter this login can read.
    #[default]
    Unknown,
}

/// Why a table was not compared at all.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum NotRun {
    LeftOut {
        why: LeftOutReason,
    },
    /// Found in the database, absent from the plan.
    NotInPlan,
    /// In the plan, absent from the database.
    TableMissing {
        side: SideName,
    },
    ColumnMissing {
        side: SideName,
        column: String,
    },
    /// Both connections lead to this one table.
    SameTable,
    /// A row policy decides which rows this login sees.
    RowsHidden {
        side: SideName,
    },
    Cancelled,
    /// The server or the connection did not hand over the whole result.
    Incomplete {
        what: Incomplete,
    },
    Failed {
        message: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Incomplete {
    /// A value arrived cut to a preview.
    Shortened,
    /// Rows were kept back by the connection.
    HeldBack,
    /// The result ended before the server said it was complete.
    EndedEarly,
    /// The server or the connection stopped the query.
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SideName {
    Source,
    Target,
}

/// Minimum, maximum, sum and count of non-empty values.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Totals {
    pub values: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimum: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maximum: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sum: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnReport {
    pub source: String,
    pub target: String,
    pub source_type: String,
    pub target_type: String,
    /// Absent when the pair could not be compared.
    pub kind: Option<Kind>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conversions: Vec<Conversion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incomparable: Option<Incomparable>,
    /// Left out by the large-object setting.
    #[serde(default)]
    pub skipped: bool,
    /// The server alters what it shows this login, by masking or redaction.
    #[serde(default)]
    pub masked: bool,
    /// Values a tolerance changed before comparing, both sides together.
    #[serde(default)]
    pub tolerated: u64,
    /// Examples in which this column differs.
    #[serde(default)]
    pub in_examples: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_totals: Option<Totals>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_totals: Option<Totals>,
}

impl ColumnReport {
    pub fn is_compared(&self) -> bool {
        self.kind.is_some() && !self.skipped && !self.masked
    }

    /// Whether every total both servers gave agrees. `None` when there is
    /// nothing to compare, or a tolerance makes totals legitimately differ.
    pub fn totals_agree(&self) -> Option<bool> {
        let (a, b) = (self.source_totals.as_ref()?, self.target_totals.as_ref()?);
        if self.tolerated > 0 {
            return None;
        }
        let both = [
            (&a.minimum, &b.minimum),
            (&a.maximum, &b.maximum),
            (&a.sum, &b.sum),
        ];
        let known: Vec<bool> = both
            .iter()
            .filter(|(x, y)| x.is_some() && y.is_some())
            .map(|(x, y)| x == y)
            .chain((a.values.is_some() && b.values.is_some()).then_some(a.values == b.values))
            .collect();
        (!known.is_empty()).then(|| known.into_iter().all(|same| same))
    }
}

/// A value as shown in the report: shortened, with its full size.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shown {
    /// `None` is NULL.
    pub text: Option<String>,
    /// Characters, or bytes for binary data.
    #[serde(default)]
    pub length: u64,
    #[serde(default)]
    pub shortened: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExampleKind {
    /// On the source only.
    Missing,
    /// On the target only.
    Extra,
    Changed,
    /// The key repeats, so rows cannot be paired one to one.
    RepeatedKey,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CellDifference {
    /// Source column name.
    pub column: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Shown>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<Shown>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<Hint>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Example {
    pub kind: ExampleKind,
    /// Key values, or the whole row when there is no key. Empty when values
    /// are kept out of the report.
    #[serde(default)]
    pub key: Vec<Shown>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cells: Vec<CellDifference>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableReport {
    pub source: Option<TableName>,
    pub target: Option<TableName>,
    pub verdict: Verdict,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_run: Option<NotRun>,
    pub source_rows: Option<u64>,
    pub target_rows: Option<u64>,
    /// Source names of the key columns; empty when rows were compared whole.
    #[serde(default)]
    pub key: Vec<String>,
    #[serde(default)]
    pub counts: DiffCounts,
    /// The table was not read to the end: there may be more of everything than
    /// was counted.
    #[serde(default)]
    pub counts_are_minimum: bool,
    #[serde(default)]
    pub columns: Vec<ColumnReport>,
    #[serde(default)]
    pub skipped_source_columns: Vec<String>,
    #[serde(default)]
    pub skipped_target_columns: Vec<String>,
    #[serde(default)]
    pub examples: Vec<Example>,
    /// Example rows read a second time, and how many had become equal.
    #[serde(default)]
    pub reread: u64,
    #[serde(default)]
    pub resolved_on_reread: u64,
    pub source_activity: Activity,
    pub target_activity: Activity,
    pub ranges: u64,
    pub ranges_done: u64,
    /// Ranges settled by checksums both servers computed.
    #[serde(default)]
    pub ranges_by_checksum: u64,
    #[serde(default)]
    pub tolerances: Tolerances,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    /// What could not be found out about this table.
    pub doubts: Vec<Doubt>,
    /// Kept from an earlier, interrupted run.
    #[serde(default)]
    pub from_earlier_run: bool,
}

impl TableReport {
    pub fn not_run(source: Option<TableName>, target: Option<TableName>, why: NotRun) -> Self {
        Self {
            source,
            target,
            verdict: Verdict::NotChecked,
            not_run: Some(why),
            source_rows: None,
            target_rows: None,
            key: Vec::new(),
            counts: DiffCounts::default(),
            counts_are_minimum: false,
            columns: Vec::new(),
            skipped_source_columns: Vec::new(),
            skipped_target_columns: Vec::new(),
            examples: Vec::new(),
            reread: 0,
            resolved_on_reread: 0,
            source_activity: Activity::Unknown,
            target_activity: Activity::Unknown,
            ranges: 0,
            ranges_done: 0,
            ranges_by_checksum: 0,
            tolerances: Tolerances::default(),
            finished_at: None,
            doubts: Vec::new(),
            from_earlier_run: false,
        }
    }

    /// Whether some of the table was compared, but not all of it.
    pub fn cut_short(&self) -> bool {
        self.ranges_done > 0 && self.ranges_done < self.ranges
    }

    /// Set what follows from the evidence.
    pub fn conclude(&mut self) {
        self.verdict = self.decide();
        self.counts_are_minimum = self.cut_short();
    }

    pub fn title(&self) -> String {
        match (&self.source, &self.target) {
            (Some(a), Some(b)) if a != b => format!("{a} → {b}"),
            (Some(a), _) => a.to_string(),
            (None, Some(b)) => b.to_string(),
            (None, None) => String::new(),
        }
    }

    pub fn changed_while_read(&self) -> bool {
        self.source_activity == Activity::Changed || self.target_activity == Activity::Changed
    }

    /// Whether a side may have changed without anyone noticing, which the plan
    /// does not accept.
    fn changes_unseen(&self) -> bool {
        [
            (SideName::Source, self.source_activity),
            (SideName::Target, self.target_activity),
        ]
        .into_iter()
        .filter(|(_, activity)| *activity == Activity::Unknown)
        .any(|(side, _)| {
            !self
                .doubts
                .iter()
                .any(|d| d.accepted && d.about == DoubtAbout::Changes && d.side == Some(side))
        })
    }

    pub fn compared_columns(&self) -> usize {
        self.columns.iter().filter(|c| c.is_compared()).count()
    }

    /// What this table's evidence supports. A match needs every row and every
    /// column of both sides, read to the end, with nothing seen changing and
    /// nothing in doubt.
    pub fn decide(&self) -> Verdict {
        // Rows that were different on the first read and equal on the second
        // are movement, not loss, but only if every one was read again.
        let settled = self.resolved_on_reread > 0
            && self.resolved_on_reread == self.reread
            && self.reread == self.counts.differences();
        if self.counts.differences() > 0 && !settled {
            return Verdict::Different;
        }
        if self.not_run.is_some() || self.ranges_done < self.ranges || self.ranges == 0 {
            return Verdict::NotChecked;
        }
        if self.source_rows != self.target_rows && !settled {
            return Verdict::Different;
        }
        let masked = self.columns.iter().any(|c| c.masked);
        if self.columns.iter().any(|c| c.incomparable.is_some())
            || (self.compared_columns() == 0 && !masked)
        {
            return Verdict::NotComparable;
        }
        let partial = !self.skipped_source_columns.is_empty()
            || !self.skipped_target_columns.is_empty()
            || self.columns.iter().any(|c| !c.is_compared());
        let read_everything =
            self.source_rows == Some(self.counts.equal) && self.target_rows == self.source_rows;
        let totals_differ = self.columns.iter().any(|c| c.totals_agree() == Some(false));
        if partial
            || self.doubts.iter().any(|doubt| !doubt.accepted)
            || self.changes_unseen()
            || settled
            || self.changed_while_read()
            || !read_everything
            || totals_differ
        {
            return Verdict::NotChecked;
        }
        Verdict::Matched
    }
}

/// One side as it was opened, whatever the plan or a saved connection says now.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SideReport {
    pub connection: String,
    pub engine: String,
    /// The database, or the Oracle service.
    pub database: String,
    /// Host and port, or the path of a file.
    #[serde(default)]
    pub server: String,
    /// The user name, where the way of signing in has one.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub login: String,
    /// Reached through a relay, a proxy or a tunnel instead of directly.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub indirect: bool,
    /// The schemas the plan names. Empty when it asks for all of them.
    #[serde(default)]
    pub schemas: Vec<String>,
    /// The schemas tables were found in.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub schemas_read: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StructureStatus {
    Checked,
    /// Switched off in the plan.
    Off,
    /// Stopped before it ran, or the catalog could not be read.
    NotChecked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Every table the plan asks for matched and nothing was lost.
    Matched,
    Different,
    /// No difference was found, but not everything could be proven.
    NotProven,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub version: u32,
    /// The app and its version, which only the caller of `run` knows.
    pub produced_by: String,
    pub plan_name: String,
    pub plan_fingerprint: String,
    pub source: SideReport,
    pub target: SideReport,
    pub started_at: String,
    pub finished_at: String,
    /// When earlier parts of a resumed run started.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub earlier_runs: Vec<String>,
    pub cancelled: bool,
    /// What could not be found out about the databases as a whole; each table
    /// has its own.
    pub doubts: Vec<Doubt>,
    pub outcome: Outcome,
    pub tolerances: Tolerances,
    pub tables: Vec<TableReport>,
    pub structure_status: StructureStatus,
    pub structure: Vec<Finding>,
    pub values_included: bool,
}

impl Report {
    pub fn count(&self, verdict: Verdict) -> usize {
        self.tables.iter().filter(|t| t.verdict == verdict).count()
    }

    pub fn decide(&self) -> Outcome {
        let lost = self.structure.iter().any(Finding::is_problem);
        if lost || self.count(Verdict::Different) > 0 {
            return Outcome::Different;
        }
        if self.cancelled {
            return Outcome::Cancelled;
        }
        // Tables the plan's author left out do not count against it. They
        // stay listed as not checked.
        let asked_for = |t: &&TableReport| {
            !matches!(
                t.not_run,
                Some(NotRun::LeftOut {
                    why: LeftOutReason::Excluded | LeftOutReason::Derived
                })
            )
        };
        let mut tables = self.tables.iter().filter(asked_for).peekable();
        let proven = tables.peek().is_some()
            && tables.all(|t| t.verdict == Verdict::Matched)
            && self.doubts().iter().all(|doubt| doubt.accepted)
            && self.structure_status != StructureStatus::NotChecked
            && self.structure.is_empty();
        if proven {
            Outcome::Matched
        } else {
            Outcome::NotProven
        }
    }

    /// Everything in doubt, about the databases or any table asked for, once.
    /// An open doubt comes before the same one accepted.
    pub fn doubts(&self) -> Vec<Doubt> {
        let mut all: Vec<Doubt> = Vec::new();
        let tables = self.tables.iter().flat_map(|table| &table.doubts);
        for doubt in self.doubts.iter().chain(tables) {
            let known = all
                .iter_mut()
                .find(|d| d.about == doubt.about && d.side == doubt.side);
            match known {
                Some(known) if known.accepted && !doubt.accepted => *known = doubt.clone(),
                Some(_) => {}
                None => all.push(doubt.clone()),
            }
        }
        all
    }

    /// Values a tolerance changed before they were compared.
    pub fn tolerated(&self) -> u64 {
        self.tables
            .iter()
            .flat_map(|t| &t.columns)
            .map(|c| c.tolerated)
            .sum()
    }

    /// Tables another run of the same plan could still finish.
    pub fn has_unfinished_tables(&self) -> bool {
        self.tables.iter().any(|t| {
            matches!(
                t.not_run,
                Some(NotRun::Cancelled | NotRun::Incomplete { .. } | NotRun::Failed { .. })
            )
        })
    }

    /// Read a saved report, refusing one whose results do not follow from the
    /// evidence it holds.
    pub fn from_json(text: &str) -> Result<Self, String> {
        let report: Self = serde_json::from_str(text)
            .map_err(|error| format!("this is not a migration check report: {error}"))?;
        if report.version != REPORT_VERSION {
            return Err(format!(
                "this report is version {}; this SQLly reads version {REPORT_VERSION}",
                report.version
            ));
        }
        if report
            .tables
            .iter()
            .any(|t| t.verdict != t.decide() || t.counts_are_minimum != t.cut_short())
            || report.outcome != report.decide()
        {
            return Err(
                "the results in this report do not follow from its counts; it was changed after the run"
                    .to_string(),
            );
        }
        Ok(report)
    }

    pub fn to_json(&self) -> String {
        let mut text = serde_json::to_string_pretty(self).expect("reports serialize");
        text.push('\n');
        text
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(in super::super) fn matched() -> TableReport {
        let name = TableName {
            schema: "s".into(),
            table: "t".into(),
        };
        let mut table = TableReport::not_run(Some(name.clone()), Some(name), NotRun::Cancelled);
        table.not_run = None;
        table.source_rows = Some(3);
        table.target_rows = Some(3);
        table.counts.equal = 3;
        table.ranges = 2;
        table.ranges_done = 2;
        table.key = vec!["id".into()];
        table.source_activity = Activity::Quiet;
        table.target_activity = Activity::Quiet;
        table.columns = vec![ColumnReport {
            source: "id".into(),
            target: "id".into(),
            source_type: "int".into(),
            target_type: "integer".into(),
            kind: Some(Kind::Number),
            conversions: vec![],
            incomparable: None,
            skipped: false,
            masked: false,
            tolerated: 0,
            in_examples: 0,
            source_totals: None,
            target_totals: None,
        }];
        table.verdict = table.decide();
        table
    }

    /// Take a fully matched table and break one thing at a time.
    #[test]
    fn a_match_needs_all_of_the_evidence() {
        assert_eq!(matched().decide(), Verdict::Matched);
        type Break = fn(&mut TableReport);
        let cases: [(Verdict, Break); 18] = [
            (Verdict::NotChecked, |t| {
                t.source_activity = Activity::Unknown
            }),
            (Verdict::NotChecked, |t| {
                t.target_activity = Activity::Unknown
            }),
            (Verdict::NotChecked, |t| {
                let mut c = t.columns[0].clone();
                c.masked = true;
                t.columns.push(c);
            }),
            (Verdict::NotChecked, |t| t.columns[0].masked = true),
            (Verdict::NotChecked, |t| t.ranges_done = 1),
            (Verdict::NotChecked, |t| {
                t.ranges = 0;
                t.ranges_done = 0;
            }),
            (Verdict::NotChecked, |t| t.not_run = Some(NotRun::Cancelled)),
            (Verdict::NotChecked, |t| {
                t.skipped_source_columns = vec!["c".into()];
            }),
            (Verdict::NotChecked, |t| {
                t.skipped_target_columns = vec!["c".into()];
            }),
            (Verdict::NotChecked, |t| {
                let mut lob = t.columns[0].clone();
                lob.skipped = true;
                t.columns.push(lob);
            }),
            (Verdict::NotChecked, |t| {
                t.source_activity = Activity::Changed;
            }),
            (Verdict::NotChecked, |t| {
                t.target_activity = Activity::Changed;
            }),
            // Fewer rows read than counted: the scan missed something.
            (Verdict::NotChecked, |t| t.counts.equal = 2),
            (Verdict::NotComparable, |t| {
                let mut c = t.columns[0].clone();
                c.kind = None;
                c.incomparable = Some(Incomparable::Types);
                t.columns.push(c);
            }),
            (Verdict::NotComparable, |t| t.columns.clear()),
            (Verdict::Different, |t| t.counts.changed = 1),
            (Verdict::Different, |t| t.target_rows = Some(2)),
            (Verdict::NotChecked, |t| {
                t.columns[0].source_totals = Some(Totals {
                    values: Some(3),
                    ..Totals::default()
                });
                t.columns[0].target_totals = Some(Totals {
                    values: Some(2),
                    ..Totals::default()
                });
            }),
        ];
        for (i, (want, change)) in cases.into_iter().enumerate() {
            let mut table = matched();
            change(&mut table);
            assert_eq!(table.decide(), want, "case {i}");
        }
    }

    #[test]
    fn a_table_with_no_rows_on_either_side_can_match() {
        let mut table = matched();
        table.source_rows = Some(0);
        table.target_rows = Some(0);
        table.counts.equal = 0;
        assert_eq!(table.decide(), Verdict::Matched);
    }

    #[test]
    fn differences_that_settle_are_movement_only_if_all_were_reread() {
        let mut table = matched();
        table.counts.changed = 2;
        table.counts.equal = 1;
        table.reread = 2;
        table.resolved_on_reread = 2;
        assert_eq!(table.decide(), Verdict::NotChecked);
        table.resolved_on_reread = 1;
        assert_eq!(table.decide(), Verdict::Different);
        // Two of five hundred settled says nothing about the rest.
        table.counts.changed = 500;
        table.resolved_on_reread = 2;
        assert_eq!(table.decide(), Verdict::Different);
    }

    pub(in super::super) fn doubt(about: DoubtAbout, accepted: bool) -> Doubt {
        Doubt {
            about,
            side: (about != DoubtAbout::Identity).then_some(SideName::Source),
            accepted,
            detail: "GRANT IT;".into(),
        }
    }

    pub(in super::super) fn report(tables: Vec<TableReport>) -> Report {
        let side = |c: &str| SideReport {
            connection: c.into(),
            engine: "PostgreSQL".into(),
            database: "app".into(),
            ..SideReport::default()
        };
        let mut report = Report {
            version: REPORT_VERSION,
            produced_by: "SQLly test".into(),
            plan_name: "move".into(),
            plan_fingerprint: "0".repeat(64),
            source: side("old"),
            target: side("new"),
            started_at: "2026-12-24T10:00:00Z".into(),
            finished_at: "2026-12-24T10:05:00Z".into(),
            earlier_runs: vec![],
            cancelled: false,
            doubts: vec![],
            outcome: Outcome::NotProven,
            tolerances: Tolerances::default(),
            tables,
            structure_status: StructureStatus::Checked,
            structure: vec![],
            values_included: true,
        };
        report.outcome = report.decide();
        report
    }

    #[test]
    fn the_overall_result_is_no_better_than_its_worst_table() {
        assert_eq!(report(vec![matched()]).outcome, Outcome::Matched);
        assert_eq!(report(vec![]).outcome, Outcome::NotProven);

        let left_out = |why| TableReport::not_run(None, None, NotRun::LeftOut { why });
        let excluded = report(vec![matched(), left_out(LeftOutReason::Excluded)]);
        assert_eq!(excluded.outcome, Outcome::Matched);
        assert_eq!(excluded.count(Verdict::NotChecked), 1);
        assert_eq!(
            report(vec![left_out(LeftOutReason::Excluded)]).outcome,
            Outcome::NotProven
        );
        assert_eq!(
            report(vec![matched(), left_out(LeftOutReason::NoPartner)]).outcome,
            Outcome::NotProven
        );

        let mut different = matched();
        different.verdict = Verdict::Different;
        // A difference is a difference, whatever else is unknown.
        let mut unknown = matched();
        unknown.doubts = vec![doubt(DoubtAbout::Redaction, false)];
        unknown.counts.changed = 1;
        assert_eq!(unknown.decide(), Verdict::Different);
        assert_eq!(
            report(vec![matched(), left_out(LeftOutReason::Derived)]).outcome,
            Outcome::Matched
        );
        assert_eq!(
            report(vec![matched(), left_out(LeftOutReason::NotPlain)]).outcome,
            Outcome::NotProven
        );
        let mut r = report(vec![matched(), different]);
        assert_eq!(r.outcome, Outcome::Different);
        assert!(r.remarks().is_empty());
        r.cancelled = true;
        assert_eq!(r.decide(), Outcome::Different);
        // Differences come first, but the report still says it was stopped.
        r.tables[0].columns[0].tolerated = 3;
        let remarks = r.remarks();
        assert_eq!(remarks.len(), 2);
        for remark in remarks {
            let remark = remark.to_string();
            assert!(super::super::render::text(&r).contains(&remark));
            assert!(super::super::render::html(&r).contains(&remark));
        }

        let mut r = report(vec![matched()]);
        r.structure_status = StructureStatus::NotChecked;
        assert_eq!(r.decide(), Outcome::NotProven);
        r.cancelled = true;
        assert_eq!(r.decide(), Outcome::Cancelled);
    }

    /// The rule for every unknown there is, on a table and on the whole run.
    #[test]
    fn nothing_in_doubt_is_ever_a_match_unless_the_plan_accepts_it() {
        for about in DoubtAbout::ALL {
            let mut table = matched();
            table.doubts = vec![doubt(about, false)];
            assert_eq!(table.decide(), Verdict::NotChecked, "{about:?}");
            table.doubts = vec![doubt(about, true)];
            assert_eq!(table.decide(), Verdict::Matched, "{about:?}");
            // One acceptance does not cover another doubt.
            table.doubts.push(doubt(DoubtAbout::Redaction, false));
            assert_eq!(table.decide(), Verdict::NotChecked, "{about:?}");

            let mut r = report(vec![matched()]);
            r.doubts = vec![doubt(about, false)];
            assert_eq!(r.decide(), Outcome::NotProven, "{about:?}");
            r.doubts = vec![doubt(about, true)];
            assert_eq!(r.decide(), Outcome::Matched, "{about:?}");
            let said = r.remarks()[0].to_string();
            assert!(said.starts_with("ACCEPTED, NOT VERIFIED"), "{said}");

            // A verdict that ignored the doubt does not get past the report.
            let mut careless = matched();
            careless.doubts = vec![doubt(about, false)];
            assert_eq!(careless.verdict, Verdict::Matched);
            assert_eq!(
                report(vec![careless]).outcome,
                Outcome::NotProven,
                "{about:?}"
            );
        }
        // Accepting that changes go unseen counts for the side it names.
        let mut table = matched();
        table.source_activity = Activity::Unknown;
        table.doubts = vec![doubt(DoubtAbout::Changes, true)];
        assert_eq!(table.decide(), Verdict::Matched);
        table.target_activity = Activity::Unknown;
        assert_eq!(table.decide(), Verdict::NotChecked);
    }

    #[test]
    fn a_report_that_leaves_out_its_doubts_is_refused() {
        let text = report(vec![matched()]).to_json();
        let mut value: serde_json::Value = serde_json::from_str(&text).unwrap();
        value.as_object_mut().unwrap().remove("doubts");
        assert!(Report::from_json(&value.to_string()).is_err());
    }

    #[test]
    fn reports_read_back() {
        let r = report(vec![matched()]);
        assert_eq!(Report::from_json(&r.to_json()).unwrap(), r);
        let mut edited = report(vec![matched()]);
        edited.tables[0].counts.changed = 5;
        assert!(Report::from_json(&edited.to_json()).is_err());
    }
}
