//! The DevOps checks as tables for the CLI and the MCP tools, and finding
//! workspaces, items and stages by the name a user typed.

use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::{Map, Value, json};

use super::Coverage;
use super::deploy::{DeployReview, ItemCheck, Unchecked};
use super::git::{ChangeKind, SyncStatus};
use super::repoint::{LakeSource, SourceFinding, Verdict};
use super::runs::LivySession;
use super::schedule_edit::StoredSchedule;
use super::variables::{StageValue, VariableRow};
use super::warehouse_schema::LossReason;
use crate::deployment::PipelineStage;
use crate::export::{csv_field, csv_notice, md_cell};
use crate::jobs::JobInstance;
use crate::model::{Item, Workspace};
use crate::rest::{FabricClient, FabricTransport, Sleeper};
use crate::schedules::{MonthlyOccurrence, ScheduleConfig};

/// A titled table with the notes a reader needs to judge it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
    /// What is missing, risky or partial.
    pub notes: Vec<String>,
}

impl Report {
    fn new(columns: &[&str]) -> Self {
        Self {
            columns: columns.iter().map(|c| c.to_string()).collect(),
            ..Default::default()
        }
    }

    pub fn to_json(&self) -> String {
        let rows: Vec<Value> = self
            .rows
            .iter()
            .map(|row| {
                let cells = self
                    .columns
                    .iter()
                    .cloned()
                    .zip(row.iter().map(|c| json!(c)));
                Value::Object(cells.collect::<Map<_, _>>())
            })
            .collect();
        format!("{:#}", json!({ "notes": self.notes, "rows": rows }))
    }

    pub fn to_csv(&self) -> String {
        let mut out: String = self.notes.iter().map(|n| csv_notice(n)).collect();
        for row in std::iter::once(&self.columns).chain(&self.rows) {
            let cells: Vec<String> = row.iter().map(|c| csv_field(c)).collect();
            out.push_str(&cells.join(","));
            out.push_str("\r\n");
        }
        out
    }

    pub fn to_markdown(&self) -> String {
        let mut out = String::new();
        for note in &self.notes {
            out.push_str(&format!("{}\n\n", md_cell(note)));
        }
        let line = |cells: Vec<String>| format!("| {} |\n", cells.join(" | "));
        out.push_str(&line(self.columns.iter().map(|c| md_cell(c)).collect()));
        out.push_str(&line(vec!["---".to_string(); self.columns.len()]));
        for row in &self.rows {
            out.push_str(&line(row.iter().map(|c| md_cell(c)).collect()));
        }
        out
    }

    fn add_coverage(&mut self, coverage: &Coverage) {
        for (name, why) in &coverage.unread {
            self.notes.push(format!("Could not read {name}: {why:?}"));
        }
        if coverage.left_out > 0 {
            self.notes.push(format!(
                "{} more items were not read, because one check reads at most {}",
                coverage.left_out,
                super::MAX_DEFINITIONS
            ));
        }
    }
}

fn change(kind: Option<&ChangeKind>) -> String {
    match kind {
        None => String::new(),
        Some(ChangeKind::Added) => "added".into(),
        Some(ChangeKind::Deleted) => "deleted".into(),
        Some(ChangeKind::Modified) => "modified".into(),
        Some(ChangeKind::Other(raw)) => raw.clone(),
    }
}

pub fn git_status(status: &SyncStatus) -> Report {
    let mut out = Report::new(&[
        "item",
        "type",
        "status",
        "workspace_change",
        "git_change",
        "file",
    ]);
    out.notes.push(format!(
        "Workspace is at {}, Git is at {}",
        status.workspace_head.as_deref().unwrap_or("no commit"),
        status.remote_head.as_deref().unwrap_or("no commit")
    ));
    for item in &status.changes {
        let row = |workspace, remote, file: &str| {
            vec![
                item.name.clone(),
                item.item_type.api_name().to_string(),
                item.badge().api_name().to_string(),
                change(workspace),
                change(remote),
                file.to_string(),
            ]
        };
        out.rows
            .push(row(item.workspace.as_ref(), item.remote.as_ref(), ""));
        out.rows.extend(
            item.files
                .iter()
                .map(|f| row(f.workspace.as_ref(), f.remote.as_ref(), &f.path)),
        );
    }
    out
}

pub fn loss_reason(reason: &LossReason) -> String {
    match reason {
        LossReason::ColumnRemoved { column } => format!("column {column} is removed"),
        LossReason::TypeChanged { column, from, to } => {
            format!("column {column} changes from {from} to {to}")
        }
        LossReason::BecameRequired { column } => {
            format!("column {column} no longer accepts empty values")
        }
        LossReason::Rebuilt { column } => format!("column {column} has to be rebuilt"),
        LossReason::RequiredColumnAdded { column } => {
            format!("new column {column} is required and existing rows have no value")
        }
    }
}

fn unchecked(why: &Unchecked) -> String {
    match why {
        Unchecked::Unreadable(kind) => format!("its definition could not be read ({kind:?})"),
        Unchecked::NoScripts => "its definition has no table scripts".into(),
        Unchecked::TypeNotDescribed => "the definition of this type does not list tables".into(),
        Unchecked::UnknownType => "SQLLY does not know if this type holds tables".into(),
    }
}

/// Every item with every table that may lose data or was not checked.
pub fn deploy_review(review: &DeployReview) -> Report {
    let mut out = Report::new(&["item", "type", "action", "result", "table", "why"]);
    out.notes.push(format!(
        "Deploying from {} to {}",
        review.source.display_name, review.target.display_name
    ));
    if review.has_unchecked() {
        out.notes
            .push("Some tables could not be checked. They may lose data.".into());
    }
    if review.items.iter().any(|i| i.pair_is_guess) {
        out.notes
            .push("Some items were matched to the target by name only.".into());
    }
    for item in &review.items {
        let row = |result: &str, table: &str, why: String| {
            vec![
                item.source.display_name.clone(),
                item.source.item_type.api_name().to_string(),
                if item.target.is_some() {
                    "replace".to_string()
                } else {
                    "create".to_string()
                },
                result.to_string(),
                table.to_string(),
                why,
            ]
        };
        match &item.check {
            ItemCheck::NoTables => out.rows.push(row("no_tables", "", String::new())),
            ItemCheck::Unchecked(why) => out.rows.push(row("not_checked", "", unchecked(why))),
            ItemCheck::Compared(check) => {
                for risk in &check.risks {
                    let why: Vec<String> = risk.reasons.iter().map(loss_reason).collect();
                    out.rows
                        .push(row("may_lose_data", &risk.table, why.join("; ")));
                }
                for file in &check.unread {
                    out.rows.push(row(
                        "not_checked",
                        file,
                        "the file could not be read".into(),
                    ));
                }
                if check.risks.is_empty() && check.unread.is_empty() {
                    out.rows.push(row(
                        "no_loss_found",
                        "",
                        format!("{} tables compared", check.compared),
                    ));
                }
            }
        }
    }
    out
}

pub fn model_sources(findings: &[SourceFinding], coverage: &Coverage) -> Report {
    let mut out = Report::new(&["model", "expression", "result", "reads_from", "expected"]);
    out.add_coverage(coverage);
    for f in findings {
        let source = match &f.source {
            LakeSource::Sql { server, database } => format!("{server} / {database}"),
            LakeSource::OneLake { workspace, item } => format!("{workspace} / {item}"),
            LakeSource::Unreadable => String::new(),
        };
        let (result, reads, expected) = match &f.verdict {
            Verdict::SameWorkspace => ("ok", source, String::new()),
            Verdict::WrongStage {
                actual,
                actual_stage,
                expected,
            } => (
                "wrong_stage",
                format!("{} ({actual_stage})", actual.display_name),
                expected
                    .as_ref()
                    .map(|i| format!("{} ({})", i.display_name, i.key.item_id))
                    .unwrap_or_default(),
            ),
            Verdict::OtherWorkspace { actual } => (
                "other_workspace",
                actual.display_name.clone(),
                String::new(),
            ),
            Verdict::NotFound => ("not_found", source, String::new()),
            Verdict::Unreadable => ("not_understood", source, String::new()),
        };
        out.rows.push(vec![
            f.model_name.clone(),
            f.expression.clone(),
            result.to_string(),
            reads,
            expected,
        ]);
    }
    out
}

/// `workspaces` are the ids and names the rows' values are for, in order.
pub fn variables(
    workspaces: &[(String, String)],
    rows: &[VariableRow],
    coverage: &Coverage,
) -> Report {
    let mut out = Report::new(&["library", "variable"]);
    out.columns
        .extend(workspaces.iter().map(|(_, name)| name.clone()));
    out.columns.push("used_by".into());
    out.add_coverage(coverage);
    let ids: Vec<String> = workspaces.iter().map(|(id, _)| id.clone()).collect();
    for row in rows {
        if row.is_broken(&ids) {
            out.notes.push(format!(
                "{}/{} is used in a workspace that does not have it",
                row.library, row.variable
            ));
        }
        let mut cells = vec![row.library.clone(), row.variable.clone()];
        cells.extend(row.values.iter().map(|v| match v {
            StageValue::Value { value, .. } => value.clone(),
            StageValue::DefaultOnly(value) => {
                format!("{value} (default; active value set unknown)")
            }
            StageValue::MissingVariable => "(no such variable)".into(),
            StageValue::MissingLibrary => "(no such library)".into(),
        }));
        let mut uses: Vec<String> = row.uses.iter().map(|u| u.item_name.clone()).collect();
        uses.sort();
        uses.dedup();
        cells.push(uses.join(", "));
        out.rows.push(cells);
    }
    out
}

fn time(at: Option<DateTime<Utc>>) -> String {
    at.map(|t| t.to_rfc3339()).unwrap_or_default()
}

pub fn job_runs(runs: &[JobInstance]) -> Report {
    let mut out = Report::new(&["run_id", "job_type", "status", "start", "end", "error"]);
    out.rows = runs
        .iter()
        .map(|r| {
            vec![
                r.id.clone(),
                r.job_type.clone(),
                r.status.api_name().to_string(),
                time(r.start),
                time(r.end),
                r.failure_message.clone().unwrap_or_default(),
            ]
        })
        .collect();
    out
}

pub fn livy_sessions(sessions: &[LivySession], complete: bool) -> Report {
    let mut out = Report::new(&[
        "session_id",
        "item",
        "type",
        "state",
        "submitter",
        "submitted",
        "queued_seconds",
        "running_seconds",
        "run_id",
        "cancel_reason",
    ]);
    if !complete {
        out.notes
            .push("Fabric listed only part of the sessions".into());
    }
    let secs = |n: Option<u64>| n.map(|n| n.to_string()).unwrap_or_default();
    out.rows = sessions
        .iter()
        .map(|l| {
            vec![
                l.id.clone(),
                l.item_name.clone(),
                l.item_type.api_name().to_string(),
                l.state.api_name().to_string(),
                l.submitter.clone().unwrap_or_default(),
                time(l.submitted),
                secs(l.queued_secs),
                secs(l.running_secs),
                l.run_id.clone().unwrap_or_default(),
                l.cancel_reason.clone().unwrap_or_default(),
            ]
        })
        .collect();
    out
}

pub fn schedule_words(config: &ScheduleConfig) -> String {
    let times = |times: &[chrono::NaiveTime]| {
        times
            .iter()
            .map(|t| t.format("%H:%M").to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    match config {
        ScheduleConfig::Interval { minutes } => format!("every {minutes} minutes"),
        ScheduleConfig::Daily { times: at } => format!("daily at {}", times(at)),
        ScheduleConfig::Weekly {
            weekdays,
            times: at,
        } => {
            let days: Vec<String> = weekdays.iter().map(ToString::to_string).collect();
            format!("weekly on {} at {}", days.join(", "), times(at))
        }
        ScheduleConfig::Monthly {
            recurrence,
            occurrence,
            times: at,
        } => {
            let on = match occurrence {
                MonthlyOccurrence::DayOfMonth(day) => format!("day {day}"),
                MonthlyOccurrence::OrdinalWeekday { week, weekday } => {
                    format!("{weekday} number {week}")
                }
            };
            format!("every {recurrence} months on {on} at {}", times(at))
        }
        ScheduleConfig::Other { raw_type } => format!("unsupported type {raw_type}"),
    }
}

pub fn schedules(items: &[StoredSchedule], complete: bool) -> Report {
    let mut out = Report::new(&[
        "schedule_id",
        "job_type",
        "enabled",
        "schedule",
        "start",
        "end",
        "time_zone",
    ]);
    if !complete {
        out.notes
            .push("Fabric listed only part of the schedules".into());
    }
    let date = |at: Option<NaiveDateTime>| {
        at.map(|d| d.format("%Y-%m-%dT%H:%M:%S").to_string())
            .unwrap_or_default()
    };
    out.rows = items
        .iter()
        .map(|st| {
            let p = &st.parsed;
            vec![
                p.id.clone(),
                p.job_type.clone(),
                p.enabled.to_string(),
                schedule_words(&p.config),
                date(p.start),
                date(p.end),
                p.time_zone.clone().unwrap_or_default(),
            ]
        })
        .collect();
    out
}

/// The one thing with this id, or else with exactly this name.
pub fn pick<'a, T>(
    what: &str,
    all: &'a [T],
    wanted: &str,
    id_and_name: impl Fn(&T) -> (&str, &str),
) -> Result<&'a T, String> {
    // Some things have no id, so an empty one would match them.
    if wanted.trim().is_empty() {
        return Err(format!("name the {what}"));
    }
    if let Some(found) = all
        .iter()
        .find(|x| id_and_name(x).0.eq_ignore_ascii_case(wanted))
    {
        return Ok(found);
    }
    let named: Vec<&T> = all.iter().filter(|x| id_and_name(x).1 == wanted).collect();
    match named.as_slice() {
        [one] => Ok(*one),
        [] => Err(format!("no {what} is named or has the id \"{wanted}\"")),
        many => Err(format!(
            "{} of the {what}s are named \"{wanted}\"; use the id: {}",
            many.len(),
            many.iter()
                .map(|x| id_and_name(x).0)
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

impl<T: FabricTransport + ?Sized, S: Sleeper + ?Sized> FabricClient<'_, T, S> {
    /// A workspace by id or exact name.
    pub async fn find_workspace(&self, wanted: &str) -> Result<Workspace, String> {
        let all = self
            .retry_throttled(|| self.list_workspaces())
            .await
            .map_err(|e| e.to_string())?;
        pick("workspace", &all.items, wanted, |w| {
            (w.id.as_str(), w.display_name.as_str())
        })
        .cloned()
        .map_err(|e| partial(e, all.complete))
    }

    /// An item of a workspace by id or exact name.
    pub async fn find_item(&self, workspace_id: &str, wanted: &str) -> Result<Item, String> {
        let all = self
            .retry_throttled(|| self.list_items(workspace_id))
            .await
            .map_err(|e| e.to_string())?;
        pick("item", &all.items, wanted, |i| {
            (i.key.item_id.as_str(), i.display_name.as_str())
        })
        .cloned()
        .map_err(|e| partial(e, all.complete))
    }

    /// A deployment pipeline by id or exact name: its id, the stage to
    /// deploy from (the first when none is named) and the one after it.
    pub async fn find_stages(
        &self,
        pipeline: &str,
        from: Option<&str>,
    ) -> Result<(String, PipelineStage, PipelineStage), String> {
        let all = self
            .retry_throttled(|| self.list_deployment_pipelines())
            .await
            .map_err(|e| e.to_string())?;
        let pipeline = pick("deployment pipeline", &all.items, pipeline, |p| {
            (p.id.as_str(), p.display_name.as_str())
        })
        .map_err(|e| partial(e, all.complete))?;
        let stages = self
            .retry_throttled(|| self.list_pipeline_stages(&pipeline.id))
            .await
            .map_err(|e| e.to_string())?;
        let (source, target) = stage_pair(&stages.items, from)?;
        Ok((pipeline.id.clone(), source, target))
    }
}

/// The stage to deploy from and the next one.
pub fn stage_pair(
    stages: &[PipelineStage],
    from: Option<&str>,
) -> Result<(PipelineStage, PipelineStage), String> {
    let mut stages = stages.to_vec();
    stages.sort_by_key(|s| s.order);
    let source = match from {
        Some(wanted) => pick("stage", &stages, wanted, |s| {
            (s.id.as_str(), s.display_name.as_str())
        })?,
        None => stages.first().ok_or("the pipeline has no stages")?,
    };
    let target = stages
        .iter()
        .find(|s| s.order > source.order)
        .ok_or_else(|| format!("{} is the last stage", source.display_name))?;
    Ok((source.clone(), target.clone()))
}

fn partial(error: String, complete: bool) -> String {
    if complete {
        error
    } else {
        format!("{error} (Fabric listed only part of them)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_that_fits_twice_is_refused() {
        let all = [("1", "Sales"), ("2", "Sales"), ("3", "HR")];
        fn get<'a>(x: &'a (&str, &str)) -> (&'a str, &'a str) {
            (x.0, x.1)
        }
        assert_eq!(pick("item", &all, "2", get).unwrap().0, "2");
        assert_eq!(pick("item", &all, "HR", get).unwrap().0, "3");
        assert!(
            pick("item", &all, "Sales", get)
                .unwrap_err()
                .contains("1, 2")
        );
        assert!(pick("item", &all, "hr", get).is_err());
        assert!(pick("item", &[("", "Deleted")], "", get).is_err());
    }

    #[test]
    fn tables_escape_what_they_hold() {
        let report = Report {
            columns: vec!["a".into(), "b".into()],
            rows: vec![vec!["=1+1".into(), "x|y".into()]],
            notes: vec!["partial".into()],
        };
        assert!(report.to_csv().contains("'=1+1,x|y"));
        assert!(report.to_markdown().contains("x\\|y"));
        let json: Value = serde_json::from_str(&report.to_json()).unwrap();
        assert_eq!(json["rows"][0]["a"], "=1+1");
        assert_eq!(json["notes"][0], "partial");
    }

    #[test]
    fn the_git_report_lists_items_and_files() {
        let tenant = crate::sample::sample_tenant(Utc::now());
        let status = tenant
            .inventory
            .workspaces
            .iter()
            .map(|w| super::super::sample::sync_status(&w.id))
            .find(|s| !s.changes.is_empty())
            .unwrap();
        let files: usize = status.changes.iter().map(|c| c.files.len()).sum();
        let report = git_status(&status);
        assert_eq!(report.rows.len(), status.changes.len() + files);
    }
}
