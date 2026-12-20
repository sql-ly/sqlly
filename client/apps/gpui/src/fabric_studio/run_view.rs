//! Job runs beyond one workspace and one load: which workspaces a load
//! covers, how far back the list reaches, the run history kept on this
//! computer, and the Scheduled view's state and wording.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Duration, Utc, Weekday};
use sqlly_fabric::jobs::{JobInstance, sort_newest_first};
use sqlly_fabric::run_history::{RunHistory, RunOrigin, WorkspaceOutcome};
use sqlly_fabric::schedules::{
    ItemSchedule, MonthlyOccurrence, ScheduleConfig, schedule_job_types,
};
use sqlly_fabric::{Environment, Operation, ResourceKey, Support, documented_support};

use super::state::{Load, StudioState, workspace_heading};
use crate::localization::{format as tf, text as t};

/// Most items one load reads; more are reported, never silently dropped.
pub const LOAD_ITEM_LIMIT: usize = 1000;

/// Which workspaces Job runs shows and loads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunScope {
    /// The selected item's workspace.
    Workspace,
    /// Every workspace labelled Prod.
    Prod,
    /// Every workspace in the loaded inventory.
    All,
}

/// How far back the run list reaches from the last load.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunPeriod {
    Day,
    Week,
    Month,
    /// Everything kept on this computer.
    All,
}

impl RunPeriod {
    pub fn span(self) -> Option<Duration> {
        match self {
            Self::Day => Some(Duration::days(1)),
            Self::Week => Some(Duration::days(7)),
            Self::Month => Some(Duration::days(30)),
            Self::All => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunsView {
    Runs,
    Scheduled,
    Hotspots,
}

/// Schedules read in one load, with how each workspace went.
#[derive(Clone, Debug, PartialEq)]
pub struct ScheduleSet {
    pub schedules: Vec<ItemSchedule>,
    pub outcomes: Vec<WorkspaceOutcome>,
    /// Items with a schedulable job type that were checked.
    pub items: usize,
    pub read_at: DateTime<Utc>,
}

pub struct RunViewState {
    pub scope: RunScope,
    pub period: RunPeriod,
    pub view: RunsView,
    /// Runs kept for this account (live) or the sample's history. Set it
    /// through [`StudioState::show_history`], which also fills
    /// `local_runs`.
    pub history: RunHistory,
    /// The kept runs Fabric no longer lists, by item then run ID, with when
    /// Fabric last returned each. Looked up per row, so it is an index
    /// rather than a scan of `history`.
    pub local_runs: BTreeMap<ResourceKey, BTreeMap<String, DateTime<Utc>>>,
    /// How the last runs load went, per workspace.
    pub outcomes: Option<Vec<WorkspaceOutcome>>,
    /// Items the last load wanted when that was more than
    /// [`LOAD_ITEM_LIMIT`].
    pub capped: Option<usize>,
    /// When the runs on show were read; the period counts back from here.
    pub as_of: Option<DateTime<Utc>>,
    pub schedules: Load<ScheduleSet>,
}

impl Default for RunViewState {
    fn default() -> Self {
        Self {
            scope: RunScope::Workspace,
            period: RunPeriod::Month,
            view: RunsView::Runs,
            history: RunHistory::default(),
            local_runs: BTreeMap::new(),
            outcomes: None,
            capped: None,
            as_of: None,
            schedules: Load::NotLoaded,
        }
    }
}

/// Why a scoped load cannot start; each reads as a short reason beside the
/// disabled button.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScopeBlock {
    NoInventory,
    NoSelection,
    NoProd,
    NothingToRead,
}

impl ScopeBlock {
    /// The catalog key of the reason shown beside the disabled Load
    /// button. (Not named `reason_key`: the translation scanner resolves a
    /// call by method name, and the notebook has one of that name.)
    pub fn scope_block_key(self, schedules: bool) -> &'static str {
        match self {
            Self::NoInventory => "fabric_studio.history.blocked_no_inventory",
            Self::NoSelection => "fabric_studio.header.select_item_first",
            Self::NoProd => "fabric_studio.history.blocked_no_prod",
            Self::NothingToRead if schedules => "fabric_studio.schedules.blocked_none_schedulable",
            Self::NothingToRead => "fabric_studio.history.blocked_no_job_items",
        }
    }
}

/// What a scoped load reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadTargets<K> {
    pub workspaces: Vec<String>,
    pub keys: Vec<K>,
    /// Workspaces in scope whose item listing failed.
    pub not_listed: Vec<String>,
    /// Keys wanted before [`LOAD_ITEM_LIMIT`] applied, when it did.
    pub capped: Option<usize>,
}

impl StudioState {
    /// Workspace IDs the scope covers; `None` means no restriction (This
    /// workspace with nothing selected shows every kept run).
    pub fn scope_workspaces(&self) -> Option<BTreeSet<String>> {
        let inv = self.inventory.ready()?;
        match self.run_view.scope {
            RunScope::Workspace => self
                .selected
                .as_ref()
                .map(|k| BTreeSet::from([k.workspace_id.clone()])),
            RunScope::Prod => Some(
                inv.workspaces
                    .iter()
                    .filter(|w| workspace_heading(w).1 == Some(Environment::Prod))
                    .map(|w| w.id.clone())
                    .collect(),
            ),
            RunScope::All => None,
        }
    }

    /// Loaded runs inside the scope and the period (counted back from when
    /// they were read).
    pub fn scoped_runs(&self) -> Vec<&JobInstance> {
        let Some(runs) = self.runs.ready() else {
            return Vec::new();
        };
        let scope = self.scope_workspaces();
        let from = self
            .run_view
            .period
            .span()
            .zip(self.run_view.as_of)
            .map(|(span, at)| at - span);
        runs.iter()
            .filter(|r| {
                scope
                    .as_ref()
                    .is_none_or(|ids| ids.contains(&r.item.workspace_id))
            })
            .filter(|r| {
                from.is_none_or(|from| {
                    // Queued runs have no start yet; they are current.
                    r.start.or(r.end).is_none_or(|at| at >= from)
                })
            })
            .collect()
    }

    /// Runs in scope that the period hides, so the list can say so.
    pub fn runs_outside_period(&self) -> usize {
        let Some(runs) = self.runs.ready() else {
            return 0;
        };
        let scope = self.scope_workspaces();
        let in_scope = runs
            .iter()
            .filter(|r| {
                scope
                    .as_ref()
                    .is_none_or(|ids| ids.contains(&r.item.workspace_id))
            })
            .count();
        in_scope - self.scoped_runs().len()
    }

    /// When Fabric last returned a run that is now only kept on this
    /// computer; `None` for a run Fabric still lists.
    pub fn local_run_last_seen(&self, run: &JobInstance) -> Option<DateTime<Utc>> {
        self.run_view
            .local_runs
            .get(&run.item)?
            .get(run.id.as_str())
            .copied()
    }

    /// Where a listed run came from; runs not in the history (never the
    /// case after a load) count as Fabric's.
    pub fn run_origin(&self, run: &JobInstance) -> RunOrigin {
        match self.local_run_last_seen(run) {
            Some(_) => RunOrigin::LocalHistory,
            None => RunOrigin::Fabric,
        }
    }

    /// The item's name from the inventory, else the name kept with its runs.
    pub fn run_item_name(&self, key: &ResourceKey) -> Option<String> {
        self.item(key).map(|i| i.display_name.clone()).or_else(|| {
            self.run_view
                .history
                .runs
                .iter()
                .find(|r| &r.item == key)
                .and_then(|r| r.item_name.clone())
        })
    }

    /// The environment SQLLY reads for a workspace, when it has one.
    pub fn run_environment_for(&self, workspace_id: &str) -> Option<Environment> {
        workspace_heading(self.inventory.ready()?.workspace(workspace_id)?).1
    }

    /// Workspace names, from the inventory or the kept runs.
    pub fn run_workspace_name(&self, workspace_id: &str) -> String {
        self.inventory
            .ready()
            .and_then(|inv| inv.workspace(workspace_id))
            .map(|w| w.display_name.clone())
            .or_else(|| {
                self.inventory.ready().and_then(|inv| {
                    inv.failed_workspaces
                        .iter()
                        .find(|f| f.id == workspace_id)
                        .map(|f| f.name.clone())
                })
            })
            .or_else(|| {
                self.run_view
                    .history
                    .runs
                    .iter()
                    .find(|r| r.item.workspace_id == workspace_id)
                    .and_then(|r| r.workspace_name.clone())
            })
            .unwrap_or_else(|| workspace_id.to_string())
    }

    /// Items (or item and job type pairs) a scoped load reads: every item
    /// in the scope's workspaces that `wanted` returns keys for.
    fn scope_targets<K>(
        &self,
        wanted: impl Fn(&sqlly_fabric::Item) -> Vec<K>,
    ) -> Result<LoadTargets<K>, ScopeBlock> {
        let inv = self.inventory.ready().ok_or(ScopeBlock::NoInventory)?;
        let workspaces: Vec<String> = match self.run_view.scope {
            RunScope::Workspace => vec![
                self.selected
                    .as_ref()
                    .ok_or(ScopeBlock::NoSelection)?
                    .workspace_id
                    .clone(),
            ],
            RunScope::Prod | RunScope::All => {
                let ids = self.scope_workspaces();
                inv.workspaces
                    .iter()
                    .filter(|w| ids.as_ref().is_none_or(|s| s.contains(&w.id)))
                    .map(|w| w.id.clone())
                    .collect()
            }
        };
        let not_listed: Vec<String> = inv
            .failed_workspaces
            .iter()
            .filter(|f| match self.run_view.scope {
                RunScope::Workspace => false,
                RunScope::Prod => {
                    sqlly_fabric::environment_from_name(&f.name).map(|l| l.environment)
                        == Some(Environment::Prod)
                }
                RunScope::All => true,
            })
            .map(|f| f.id.clone())
            .collect();
        if workspaces.is_empty() && not_listed.is_empty() {
            return Err(ScopeBlock::NoProd);
        }
        let mut keys: Vec<K> = inv
            .items
            .iter()
            .filter(|i| workspaces.contains(&i.key.workspace_id))
            .flat_map(&wanted)
            .collect();
        if keys.is_empty() && not_listed.is_empty() {
            return Err(ScopeBlock::NothingToRead);
        }
        let capped = (keys.len() > LOAD_ITEM_LIMIT).then_some(keys.len());
        keys.truncate(LOAD_ITEM_LIMIT);
        Ok(LoadTargets {
            workspaces,
            keys,
            not_listed,
            capped,
        })
    }

    /// Items whose runs a load in the current scope reads.
    pub fn run_load_targets(&self) -> Result<LoadTargets<ResourceKey>, ScopeBlock> {
        self.scope_targets(|i| {
            if documented_support(&i.item_type, Operation::ListJobs) == Support::Supported {
                vec![i.key.clone()]
            } else {
                Vec::new()
            }
        })
    }

    /// Item and job type pairs whose schedules a load in the current scope
    /// reads.
    pub fn schedule_load_targets(&self) -> Result<LoadTargets<(ResourceKey, String)>, ScopeBlock> {
        self.scope_targets(|i| {
            schedule_job_types(&i.item_type)
                .iter()
                .map(|jt| (i.key.clone(), jt.to_string()))
                .collect()
        })
    }

    /// Shows `history` as the run list, newest first.
    pub fn show_history(&mut self, history: RunHistory, as_of: DateTime<Utc>) {
        let mut runs = history.instances();
        sort_newest_first(&mut runs);
        let mut local: BTreeMap<ResourceKey, BTreeMap<String, DateTime<Utc>>> = BTreeMap::new();
        for run in &history.runs {
            if history.origin(run) == RunOrigin::LocalHistory {
                local
                    .entry(run.item.clone())
                    .or_default()
                    .insert(run.id.clone(), run.last_seen);
            }
        }
        self.run_view.local_runs = local;
        self.run_view.history = history;
        self.run_view.as_of = Some(as_of);
        self.set_runs(if runs.is_empty() {
            Load::NotLoaded
        } else {
            Load::Ready(runs)
        });
    }

    /// Schedules inside the scope, by workspace, item name and job type.
    pub fn scoped_schedules(&self) -> Vec<&ItemSchedule> {
        let Some(set) = self.run_view.schedules.ready() else {
            return Vec::new();
        };
        let scope = self.scope_workspaces();
        let mut out: Vec<&ItemSchedule> = set
            .schedules
            .iter()
            .filter(|s| {
                scope
                    .as_ref()
                    .is_none_or(|ids| ids.contains(&s.item.workspace_id))
            })
            .collect();
        out.sort_by_cached_key(|s| {
            (
                self.run_workspace_name(&s.item.workspace_id).to_lowercase(),
                self.run_item_name(&s.item)
                    .unwrap_or_default()
                    .to_lowercase(),
                s.job_type.clone(),
                s.id.clone(),
            )
        });
        out
    }

    /// Fills Job runs and Scheduled from the sample tenant.
    pub fn load_sample_runs(&mut self, now: DateTime<Utc>) {
        self.show_history(sqlly_fabric::sample::sample_run_history(now), now);
        self.run_view.scope = RunScope::All;
        let outcomes = sqlly_fabric::sample::sample_load_outcomes();
        self.run_view.outcomes = Some(outcomes.clone());
        let schedules = sqlly_fabric::sample::sample_schedules(now);
        // Every sample item with a job type that can be scheduled.
        let items = sqlly_fabric::sample::sample_inventory(now)
            .items
            .iter()
            .filter(|i| !schedule_job_types(&i.item_type).is_empty())
            .count();
        self.run_view.schedules = Load::Ready(ScheduleSet {
            items,
            schedules,
            outcomes,
            read_at: now,
        });
    }
}

fn weekday_name(d: Weekday) -> String {
    t(match d {
        Weekday::Mon => "fabric_studio.schedules.weekday_mon",
        Weekday::Tue => "fabric_studio.schedules.weekday_tue",
        Weekday::Wed => "fabric_studio.schedules.weekday_wed",
        Weekday::Thu => "fabric_studio.schedules.weekday_thu",
        Weekday::Fri => "fabric_studio.schedules.weekday_fri",
        Weekday::Sat => "fabric_studio.schedules.weekday_sat",
        Weekday::Sun => "fabric_studio.schedules.weekday_sun",
    })
}

fn times_list(times: &[chrono::NaiveTime]) -> String {
    times
        .iter()
        .map(|t| t.format("%H:%M").to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// The schedule in words: "Every 15 minutes", "Daily at 06:00, 18:00",
/// "Weekly on Mon, Thu at 07:30", "Monthly on day 1 at 02:00"; an unknown
/// type is named by its raw Fabric type.
pub fn schedule_words(config: &ScheduleConfig) -> String {
    match config {
        ScheduleConfig::Interval { minutes } => {
            let m = *minutes;
            if m == 1 {
                t("fabric_studio.schedules.every_minute")
            } else if m == 60 {
                t("fabric_studio.schedules.every_hour")
            } else if m == 1440 {
                t("fabric_studio.schedules.every_day")
            } else if m % 1440 == 0 {
                tf(
                    "fabric_studio.schedules.every_days",
                    &[("count", &(m / 1440).to_string())],
                )
            } else if m % 60 == 0 {
                tf(
                    "fabric_studio.schedules.every_hours",
                    &[("count", &(m / 60).to_string())],
                )
            } else {
                tf(
                    "fabric_studio.schedules.every_minutes",
                    &[("count", &m.to_string())],
                )
            }
        }
        ScheduleConfig::Daily { times } => tf(
            "fabric_studio.schedules.daily_at",
            &[("times", &times_list(times))],
        ),
        ScheduleConfig::Weekly { weekdays, times } => {
            let days = weekdays
                .iter()
                .map(|d| weekday_name(*d))
                .collect::<Vec<_>>()
                .join(", ");
            tf(
                "fabric_studio.schedules.weekly_on",
                &[("days", &days), ("times", &times_list(times))],
            )
        }
        ScheduleConfig::Monthly {
            recurrence,
            occurrence,
            times,
        } => {
            let on = match occurrence {
                MonthlyOccurrence::DayOfMonth(d) => tf(
                    "fabric_studio.schedules.day_of_month",
                    &[("day", &d.to_string())],
                ),
                MonthlyOccurrence::OrdinalWeekday { week, weekday } => tf(
                    match week {
                        1 => "fabric_studio.schedules.first_weekday",
                        2 => "fabric_studio.schedules.second_weekday",
                        3 => "fabric_studio.schedules.third_weekday",
                        4 => "fabric_studio.schedules.fourth_weekday",
                        _ => "fabric_studio.schedules.fifth_weekday",
                    },
                    &[("weekday", &weekday_name(*weekday))],
                ),
            };
            if *recurrence == 1 {
                tf(
                    "fabric_studio.schedules.monthly_on",
                    &[("on", &on), ("times", &times_list(times))],
                )
            } else {
                tf(
                    "fabric_studio.schedules.every_months_on",
                    &[
                        ("count", &recurrence.to_string()),
                        ("on", &on),
                        ("times", &times_list(times)),
                    ],
                )
            }
        }
        ScheduleConfig::Other { raw_type } => tf(
            "fabric_studio.schedules.unsupported_type",
            &[("type", raw_type.as_str())],
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{NaiveTime, TimeZone};

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 3, 1, 12, 0, 0).unwrap()
    }

    fn sample() -> StudioState {
        let mut s = StudioState::new();
        s.load_sample(now());
        s
    }

    #[test]
    fn sample_opens_on_every_workspace_with_kept_history() {
        let s = sample();
        assert_eq!(s.run_view.scope, RunScope::All);
        let ws: BTreeSet<&str> = s
            .scoped_runs()
            .iter()
            .map(|r| r.item.workspace_id.as_str())
            .collect();
        assert_eq!(ws.len(), 2, "Dev and Prod runs");
        assert!(s.run_view.history.since.is_some());
        // The 30-day period hides runs older than Fabric keeps.
        assert!(s.runs_outside_period() >= 4);
        let local: Vec<_> = s
            .scoped_runs()
            .into_iter()
            .filter(|r| s.run_origin(r) == RunOrigin::LocalHistory)
            .collect();
        assert_eq!(local.len(), 1, "one recent run only on this computer");
    }

    #[test]
    fn the_local_run_index_agrees_with_the_kept_history() {
        let s = sample();
        let history = &s.run_view.history;
        let mut local = 0;
        for stored in &history.runs {
            let run = stored.to_instance();
            let expected =
                (history.origin(stored) == RunOrigin::LocalHistory).then_some(stored.last_seen);
            assert_eq!(s.local_run_last_seen(&run), expected, "{}", stored.id);
            assert_eq!(s.run_origin(&run), history.origin(stored));
            local += usize::from(expected.is_some());
        }
        assert!(local > 0);
        // A run the history never saw counts as Fabric's.
        let mut unknown = history.runs[0].to_instance();
        unknown.id = "never-seen".into();
        assert_eq!(s.run_origin(&unknown), RunOrigin::Fabric);
    }

    #[test]
    fn all_kept_shows_the_older_runs() {
        let mut s = sample();
        let month = s.scoped_runs().len();
        let hidden = s.runs_outside_period();
        s.run_view.period = RunPeriod::All;
        assert_eq!(s.scoped_runs().len(), month + hidden);
        assert_eq!(s.runs_outside_period(), 0);
        s.run_view.period = RunPeriod::Day;
        assert!(s.scoped_runs().len() < month);
    }

    #[test]
    fn scope_narrows_to_prod_or_the_selected_workspace() {
        let mut s = sample();
        s.run_view.scope = RunScope::Prod;
        let prod = s.scope_workspaces().unwrap();
        assert_eq!(prod.len(), 1);
        assert!(
            s.scoped_runs()
                .iter()
                .all(|r| prod.contains(&r.item.workspace_id))
        );
        s.run_view.scope = RunScope::Workspace;
        let selected = s.selected.clone().unwrap();
        assert!(
            s.scoped_runs()
                .iter()
                .all(|r| r.item.workspace_id == selected.workspace_id)
        );
        // The status filter applies inside the scope.
        assert!(
            s.visible_runs()
                .iter()
                .all(|r| r.item.workspace_id == selected.workspace_id)
        );
    }

    #[test]
    fn load_targets_follow_the_scope_and_name_unlisted_workspaces() {
        let mut s = sample();
        s.run_view.scope = RunScope::All;
        let all = s.run_load_targets().unwrap();
        // Dev, Test (the deployment pipeline sample), Prod and Realtime.
        assert_eq!(all.workspaces.len(), 4);
        assert_eq!(all.not_listed.len(), 1, "Finance could not be listed");
        assert!(all.keys.len() > 3, "no 25-item cap");
        s.run_view.scope = RunScope::Prod;
        let prod = s.run_load_targets().unwrap();
        assert_eq!(prod.workspaces.len(), 1);
        assert!(prod.not_listed.is_empty());
        let sched = s.schedule_load_targets().unwrap();
        assert!(sched.keys.iter().any(|(_, jt)| jt == "Pipeline"));
        s.selected = None;
        s.run_view.scope = RunScope::Workspace;
        assert_eq!(s.run_load_targets(), Err(ScopeBlock::NoSelection));
    }

    #[test]
    fn prod_scope_without_prod_workspaces_says_why() {
        let mut s = sample();
        if let Load::Ready(inv) = &mut s.inventory {
            for w in &mut inv.workspaces {
                w.environment = None;
                w.display_name = w.display_name.replace("Prod", "Main");
            }
        }
        s.run_view.scope = RunScope::Prod;
        assert_eq!(s.run_load_targets(), Err(ScopeBlock::NoProd));
    }

    #[test]
    fn sample_schedules_are_listed_in_scope() {
        let mut s = sample();
        let all = s.scoped_schedules().len();
        assert!(all >= 5);
        s.run_view.scope = RunScope::Prod;
        assert!(s.scoped_schedules().len() < all);
    }

    #[test]
    fn schedules_read_in_words() {
        let hm = |h, m| NaiveTime::from_hms_opt(h, m, 0).unwrap();
        assert_eq!(
            schedule_words(&ScheduleConfig::Interval { minutes: 15 }),
            "Every 15 minutes"
        );
        assert_eq!(
            schedule_words(&ScheduleConfig::Interval { minutes: 120 }),
            "Every 2 hours"
        );
        assert_eq!(
            schedule_words(&ScheduleConfig::Interval { minutes: 60 }),
            "Every hour"
        );
        assert_eq!(
            schedule_words(&ScheduleConfig::Interval { minutes: 2880 }),
            "Every 2 days"
        );
        assert_eq!(
            schedule_words(&ScheduleConfig::Daily {
                times: vec![hm(6, 0), hm(18, 0)]
            }),
            "Daily at 06:00, 18:00"
        );
        assert_eq!(
            schedule_words(&ScheduleConfig::Weekly {
                weekdays: vec![Weekday::Mon, Weekday::Thu],
                times: vec![hm(7, 30)]
            }),
            "Weekly on Mon, Thu at 07:30"
        );
        assert_eq!(
            schedule_words(&ScheduleConfig::Monthly {
                recurrence: 1,
                occurrence: MonthlyOccurrence::OrdinalWeekday {
                    week: 1,
                    weekday: Weekday::Sun
                },
                times: vec![hm(3, 0)]
            }),
            "Monthly on the first Sun at 03:00"
        );
        assert_eq!(
            schedule_words(&ScheduleConfig::Monthly {
                recurrence: 3,
                occurrence: MonthlyOccurrence::DayOfMonth(15),
                times: vec![hm(2, 0)]
            }),
            "Every 3 months on day 15 at 02:00"
        );
        assert_eq!(
            schedule_words(&ScheduleConfig::Other {
                raw_type: "Yearly".into()
            }),
            "Unsupported schedule type: Yearly"
        );
    }
}
