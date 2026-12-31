//! Running, stopping and scheduling one item, and the workspace's Spark
//! sessions.

use std::collections::BTreeSet;

use chrono::{NaiveDateTime, NaiveTime, TimeZone as _, Timelike as _, Weekday};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Textarea, TextareaState};
use sqlly_fabric::devops::runs::{
    LivySession, parse_parameters, plan_cancel, plan_start, runnable_job_type,
};
use sqlly_fabric::devops::schedule_edit::{
    MAX_SCHEDULES, ScheduleDraft, ScheduleProblem, plan_create, plan_delete, plan_set_enabled,
    plan_update,
};
use sqlly_fabric::schedules::{MonthlyOccurrence, ScheduleConfig, schedule_job_types, time_zone};

use super::super::super::run_view::schedule_words;
use super::super::super::runs_ui::{status_glyph, status_label};
use super::source_control::primary_or_outline;
use super::*;

/// Runs listed under the item; the Job runs section has them all.
const RUNS_SHOWN: usize = 15;
const DATE_FORMAT: &str = "%Y-%m-%d %H:%M";
const DATE_FORMAT_SECONDS: &str = "%Y-%m-%d %H:%M:%S";
const WEEKDAYS: [(Weekday, &str); 7] = [
    (Weekday::Mon, "fabric_studio.schedules.weekday_mon"),
    (Weekday::Tue, "fabric_studio.schedules.weekday_tue"),
    (Weekday::Wed, "fabric_studio.schedules.weekday_wed"),
    (Weekday::Thu, "fabric_studio.schedules.weekday_thu"),
    (Weekday::Fri, "fabric_studio.schedules.weekday_fri"),
    (Weekday::Sat, "fabric_studio.schedules.weekday_sat"),
    (Weekday::Sun, "fabric_studio.schedules.weekday_sun"),
];

/// Items this tab can run or schedule.
pub(super) fn has_jobs(item: &Item) -> bool {
    runnable_job_type(&item.item_type).is_some() || !schedule_job_types(&item.item_type).is_empty()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Interval,
    Daily,
    Weekly,
    Monthly,
}

/// The parts of the schedule form that are not text.
struct Editor {
    /// The schedule being edited; `None` for a new one.
    existing: Option<StoredSchedule>,
    enabled: bool,
    kind: Kind,
    /// Days from Monday.
    weekdays: BTreeSet<u32>,
    /// `None`: on a day of the month. Otherwise the n-th weekday.
    nth_weekday: Option<(u32, Weekday)>,
}

/// The form's text, as typed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct FieldTexts {
    minutes: String,
    times: String,
    months: String,
    day: String,
    start: String,
    end: String,
    zone: String,
}

struct Fields {
    minutes: Entity<InputState>,
    times: Entity<InputState>,
    months: Entity<InputState>,
    day: Entity<InputState>,
    start: Entity<InputState>,
    end: Entity<InputState>,
    zone: Entity<InputState>,
}

impl Fields {
    fn read(&self, cx: &App) -> FieldTexts {
        let text = |field: &Entity<InputState>| field.read(cx).value().trim().to_string();
        FieldTexts {
            minutes: text(&self.minutes),
            times: text(&self.times),
            months: text(&self.months),
            day: text(&self.day),
            start: text(&self.start),
            end: text(&self.end),
            zone: text(&self.zone),
        }
    }

    fn write(&self, texts: FieldTexts, window: &mut Window, cx: &mut Context<FabricStudioView>) {
        for (field, text) in [
            (&self.minutes, texts.minutes),
            (&self.times, texts.times),
            (&self.months, texts.months),
            (&self.day, texts.day),
            (&self.start, texts.start),
            (&self.end, texts.end),
            (&self.zone, texts.zone),
        ] {
            field.update(cx, |st, cx| st.set_value(text, window, cx));
        }
    }
}

struct Schedules {
    items: Vec<StoredSchedule>,
    complete: bool,
}

struct Sessions {
    items: Vec<LivySession>,
    complete: bool,
    read_at: DateTime<Utc>,
}

pub(super) struct JobsTab {
    item: Option<ResourceKey>,
    runs: Load<Vec<JobInstance>>,
    schedules: Load<Schedules>,
    sessions: Load<Sessions>,
    session_grid: TextGrid,
    pub(super) parameters: Entity<TextareaState>,
    editor: Option<Editor>,
    fields: Fields,
}

impl JobsTab {
    pub(super) fn new(window: &mut Window, cx: &mut Context<FabricStudioView>) -> Self {
        Self {
            item: None,
            runs: Load::NotLoaded,
            schedules: Load::NotLoaded,
            sessions: Load::NotLoaded,
            session_grid: Default::default(),
            parameters: cx.new(|cx| {
                TextareaState::new(window, cx).auto_grow(2, 6).placeholder(
                    crate::localization::input_placeholder(
                        window,
                        cx,
                        "fabric_studio.devops.run_parameters_placeholder",
                    ),
                )
            }),
            editor: None,
            fields: Fields {
                minutes: text_field(
                    "fabric_studio.devops.schedule_minutes_placeholder",
                    window,
                    cx,
                ),
                times: text_field(
                    "fabric_studio.devops.schedule_times_placeholder",
                    window,
                    cx,
                ),
                months: text_field(
                    "fabric_studio.devops.schedule_months_placeholder",
                    window,
                    cx,
                ),
                day: text_field("fabric_studio.devops.schedule_day_placeholder", window, cx),
                start: text_field("fabric_studio.devops.schedule_date_placeholder", window, cx),
                end: text_field("fabric_studio.devops.schedule_date_placeholder", window, cx),
                zone: text_field("fabric_studio.devops.schedule_zone_placeholder", window, cx),
            },
        }
    }

    pub(super) fn clear(&mut self) {
        self.leave_item();
        self.sessions = Load::NotLoaded;
    }

    fn leave_item(&mut self) {
        self.item = None;
        self.runs = Load::NotLoaded;
        self.schedules = Load::NotLoaded;
        self.editor = None;
    }

    pub(super) fn item_id(&self) -> Option<String> {
        self.item.as_ref().map(|k| k.item_id.clone())
    }
}

/// Without the seconds, unless leaving them out would change the date.
fn date_text(at: NaiveDateTime) -> String {
    let format = if at.second() == 0 {
        DATE_FORMAT
    } else {
        DATE_FORMAT_SECONDS
    };
    at.format(format).to_string()
}

/// The schedule the form describes, or the sentence that says what is wrong
/// with it.
fn draft(editor: &Editor, f: &FieldTexts) -> Result<ScheduleDraft, String> {
    let number = |text: &str| -> Result<u32, String> {
        text.parse().map_err(|_| {
            tf(
                "fabric_studio.devops.schedule_bad_number",
                &[("text", text)],
            )
        })
    };
    let date = |text: &str| -> Result<NaiveDateTime, String> {
        NaiveDateTime::parse_from_str(text, DATE_FORMAT)
            .or_else(|_| NaiveDateTime::parse_from_str(text, DATE_FORMAT_SECONDS))
            .map_err(|_| tf("fabric_studio.devops.schedule_bad_date", &[("text", text)]))
    };
    let times = || -> Result<Vec<NaiveTime>, String> {
        f.times
            .split(',')
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(|text| {
                NaiveTime::parse_from_str(text, "%H:%M")
                    .map_err(|_| tf("fabric_studio.devops.schedule_bad_time", &[("text", text)]))
            })
            .collect()
    };
    let config = match editor.kind {
        Kind::Interval => ScheduleConfig::Interval {
            minutes: number(&f.minutes)?,
        },
        Kind::Daily => ScheduleConfig::Daily { times: times()? },
        Kind::Weekly => ScheduleConfig::Weekly {
            weekdays: WEEKDAYS
                .iter()
                .map(|(day, _)| *day)
                .filter(|d| editor.weekdays.contains(&d.num_days_from_monday()))
                .collect(),
            times: times()?,
        },
        Kind::Monthly => ScheduleConfig::Monthly {
            recurrence: number(&f.months)?,
            occurrence: match editor.nth_weekday {
                Some((week, weekday)) => MonthlyOccurrence::OrdinalWeekday { week, weekday },
                None => MonthlyOccurrence::DayOfMonth(number(&f.day)?),
            },
            times: times()?,
        },
    };
    let draft = ScheduleDraft {
        enabled: editor.enabled,
        config,
        start: date(&f.start)?,
        end: date(&f.end)?,
        time_zone: f.zone.clone(),
    };
    draft.check().map_err(|p| problem_text(&p))?;
    Ok(draft)
}

fn problem_text(problem: &ScheduleProblem) -> String {
    t(match problem {
        ScheduleProblem::EndNotAfterStart => "fabric_studio.devops.schedule_end_first",
        ScheduleProblem::UnknownTimeZone => "fabric_studio.devops.schedule_unknown_zone",
        ScheduleProblem::BadInterval => "fabric_studio.devops.schedule_bad_interval",
        ScheduleProblem::BadTimes => "fabric_studio.devops.schedule_bad_times",
        ScheduleProblem::NoWeekdays => "fabric_studio.devops.schedule_no_weekdays",
        ScheduleProblem::BadMonths => "fabric_studio.devops.schedule_bad_months",
        ScheduleProblem::UnknownType => "fabric_studio.devops.schedule_unknown_type",
        ScheduleProblem::TooManySchedules => "fabric_studio.devops.schedule_too_many",
    })
}

/// The form filled from a schedule, or with a daily default.
fn form_for(existing: Option<&StoredSchedule>, now: DateTime<Utc>) -> (Editor, FieldTexts) {
    let mut editor = Editor {
        existing: existing.cloned(),
        enabled: true,
        kind: Kind::Daily,
        weekdays: BTreeSet::from([0]),
        nth_weekday: None,
    };
    let mut f = FieldTexts {
        minutes: "60".into(),
        times: "06:00".into(),
        months: "1".into(),
        day: "1".into(),
        start: (now + chrono::Duration::days(1))
            .format("%Y-%m-%d 00:00")
            .to_string(),
        end: (now + chrono::Duration::days(366))
            .format("%Y-%m-%d 00:00")
            .to_string(),
        zone: "UTC".into(),
    };
    let Some(draft) = existing.and_then(|st| ScheduleDraft::from_schedule(&st.parsed)) else {
        return (editor, f);
    };
    editor.enabled = draft.enabled;
    f.start = date_text(draft.start);
    f.end = date_text(draft.end);
    f.zone = draft.time_zone;
    let join = |times: &[NaiveTime]| {
        times
            .iter()
            .map(|t| t.format("%H:%M").to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    match draft.config {
        ScheduleConfig::Interval { minutes } => {
            editor.kind = Kind::Interval;
            f.minutes = minutes.to_string();
        }
        ScheduleConfig::Daily { times } => f.times = join(&times),
        ScheduleConfig::Weekly { weekdays, times } => {
            editor.kind = Kind::Weekly;
            editor.weekdays = weekdays.iter().map(Weekday::num_days_from_monday).collect();
            f.times = join(&times);
        }
        ScheduleConfig::Monthly {
            recurrence,
            occurrence,
            times,
        } => {
            editor.kind = Kind::Monthly;
            f.months = recurrence.to_string();
            f.times = join(&times);
            match occurrence {
                MonthlyOccurrence::DayOfMonth(day) => f.day = day.to_string(),
                MonthlyOccurrence::OrdinalWeekday { week, weekday } => {
                    editor.nth_weekday = Some((week, weekday));
                }
            }
        }
        ScheduleConfig::Other { .. } => {}
    }
    (editor, f)
}

fn can_edit(schedule: &StoredSchedule) -> bool {
    !matches!(schedule.parsed.config, ScheduleConfig::Other { .. })
        && ScheduleDraft::from_schedule(&schedule.parsed).is_some()
}

fn starts_in_the_past(draft: &ScheduleDraft, now: DateTime<Utc>) -> bool {
    time_zone(&draft.time_zone)
        .and_then(|zone| zone.from_local_datetime(&draft.start).earliest())
        .is_some_and(|start| start < now)
}

fn draft_lines(draft: &ScheduleDraft, now: DateTime<Utc>) -> Vec<Line> {
    let mut lines = vec![
        Line::new(Severity::Info, schedule_words(&draft.config)),
        Line::new(
            Severity::Info,
            tf(
                "fabric_studio.devops.schedule_window",
                &[
                    ("start", date_text(draft.start).as_str()),
                    ("end", date_text(draft.end).as_str()),
                    ("zone", draft.time_zone.as_str()),
                ],
            ),
        ),
    ];
    if !draft.enabled {
        lines.push(Line::new(
            Severity::Info,
            t("fabric_studio.devops.schedule_saved_off"),
        ));
    } else if starts_in_the_past(draft, now) {
        lines.push(Line::new(
            Severity::Warning,
            t("fabric_studio.devops.schedule_past_start"),
        ));
    }
    lines
}

fn seconds(secs: Option<u64>) -> String {
    secs.map_or_else(String::new, |n| {
        format!("{}:{:02}:{:02}", n / 3600, n / 60 % 60, n % 60)
    })
}

/// Fabric replaces a schedule as a whole, so a change drops what the app was
/// not told about.
fn parameters_lost_line(schedule: &StoredSchedule) -> Option<Line> {
    schedule.may_lose_parameters().then(|| {
        Line::new(
            Severity::Warning,
            t("fabric_studio.devops.schedule_parameters_lost"),
        )
    })
}

impl FabricStudioView {
    pub(super) fn pick_job_item(&mut self, item_id: String, cx: &mut Context<Self>) {
        let Some(workspace_id) = self.panels.devops.workspace.clone() else {
            return;
        };
        let jobs = &mut self.panels.devops.jobs;
        jobs.leave_item();
        jobs.item = Some(ResourceKey {
            workspace_id,
            item_id,
        });
        self.load_job_item(cx);
    }

    /// The picked item with the job type its schedules and runs have.
    pub(super) fn job_item(&self) -> Option<(Item, &'static str)> {
        let item = self.state.item(self.panels.devops.jobs.item.as_ref()?)?;
        let job_type = runnable_job_type(&item.item_type)
            .or_else(|| schedule_job_types(&item.item_type).first().copied())?;
        Some((item.clone(), job_type))
    }

    pub(super) fn load_job_item(&mut self, cx: &mut Context<Self>) {
        let Some((item, job_type)) = self.job_item() else {
            return;
        };
        let key = item.key;
        self.panels.devops.jobs.editor = None;
        if self.state.is_sample() {
            let now = Utc::now();
            let runs = sqlly_fabric::sample::sample_tenant(now)
                .jobs
                .into_iter()
                .filter(|r| r.item == key)
                .collect();
            let items = sqlly_fabric::devops::sample::schedules(now)
                .into_iter()
                .filter(|st| st.parsed.item == key)
                .collect();
            let jobs = &mut self.panels.devops.jobs;
            jobs.runs = Load::Ready(runs);
            jobs.schedules = Load::Ready(Schedules {
                items,
                complete: true,
            });
            cx.notify();
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let jobs = &mut self.panels.devops.jobs;
            jobs.runs = Load::Loading;
            jobs.schedules = Load::Loading;
            cx.notify();
            let asked = key.clone();
            self.with_token(
                Op::Panel(Section::DevOps),
                cx,
                async move |live, _progress| {
                    let client = live.client();
                    let runs = client.list_job_instances(&key).await;
                    let schedules = client.list_stored_schedules(&key, job_type).await;
                    (runs, schedules)
                },
                move |this, result, _cx| {
                    let jobs = &mut this.panels.devops.jobs;
                    if jobs.item.as_ref() != Some(&asked) {
                        return;
                    }
                    match result {
                        Ok((runs, schedules)) => {
                            jobs.runs = match runs {
                                Ok(listing) => Load::Ready(listing.items),
                                Err(e) => Load::Failed(Failure::Api(e)),
                            };
                            jobs.schedules = match schedules {
                                Ok(listing) => Load::Ready(Schedules {
                                    items: listing.items,
                                    complete: listing.complete,
                                }),
                                Err(e) => Load::Failed(Failure::Api(e)),
                            };
                        }
                        Err(f) => {
                            jobs.runs = Load::Failed(f.clone());
                            jobs.schedules = Load::Failed(f);
                        }
                    }
                },
            );
        }
        #[cfg(target_arch = "wasm32")]
        let _ = job_type;
    }

    fn load_sessions(&mut self, cx: &mut Context<Self>) {
        let Some((id, _)) = self.devops_workspace() else {
            return;
        };
        let now = Utc::now();
        if self.state.is_sample() {
            let items = sqlly_fabric::devops::sample::livy_sessions(now)
                .into_iter()
                .filter(|l| l.item.as_ref().is_none_or(|k| k.workspace_id == id))
                .collect();
            self.panels.devops.jobs.sessions = Load::Ready(Sessions {
                items,
                complete: true,
                read_at: now,
            });
            cx.notify();
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.panels.devops.jobs.sessions = Load::Loading;
            cx.notify();
            let ws = id.clone();
            self.with_token(
                Op::Panel(Section::DevOps),
                cx,
                async move |live, _progress| live.client().list_livy_sessions(&ws).await,
                move |this, result, _cx| {
                    if !this.devops_workspace_is(&id) {
                        return;
                    }
                    this.panels.devops.jobs.sessions = match result {
                        Ok(Ok(listing)) => Load::Ready(Sessions {
                            items: listing.items,
                            complete: listing.complete,
                            read_at: Utc::now(),
                        }),
                        Ok(Err(e)) => Load::Failed(Failure::Api(e)),
                        Err(f) => Load::Failed(f),
                    };
                },
            );
        }
    }

    // ---- changes ----------------------------------------------------------

    fn ask_start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((item, _)) = self.job_item() else {
            return;
        };
        let Some(job_type) = runnable_job_type(&item.item_type) else {
            return;
        };
        let text = self.panels.devops.jobs.parameters.read(cx).value();
        let parameters = match parse_parameters(&text) {
            Ok(parameters) => parameters,
            Err(line) => {
                self.panels.devops.outcome = Some(Line::new(
                    Severity::Warning,
                    tf(
                        "fabric_studio.devops.run_bad_parameter",
                        &[("line", line.as_str())],
                    ),
                ));
                cx.notify();
                return;
            }
        };
        let mut lines = vec![Line::new(
            Severity::Info,
            t("fabric_studio.devops.run_effect"),
        )];
        lines.extend(
            parameters
                .iter()
                .map(|p| Line::new(Severity::Info, format!("{} = {}", p.name, p.value))),
        );
        let confirm = Confirm {
            plan: plan_start(&item.key, &item.display_name, job_type, &parameters),
            action: Action::Start {
                key: item.key.clone(),
                job_type: job_type.to_string(),
            },
            title: tf(
                "fabric_studio.devops.run_title",
                &[("item", item.display_name.as_str())],
            ),
            button: t("fabric_studio.devops.run_button"),
            lines,
            sending: false,
        };
        self.open_devops_confirm(confirm, window, cx);
    }

    fn ask_cancel(&mut self, run_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some((item, _)) = self.job_item() else {
            return;
        };
        let Some(run) = self
            .panels
            .devops
            .jobs
            .runs
            .ready()
            .and_then(|runs| runs.iter().find(|r| r.id == run_id))
        else {
            return;
        };
        let confirm = Confirm {
            plan: plan_cancel(run, &item.display_name),
            action: Action::Cancel,
            title: tf(
                "fabric_studio.devops.stop_title",
                &[("item", item.display_name.as_str())],
            ),
            button: t("fabric_studio.devops.stop_button"),
            lines: vec![
                Line::new(Severity::Warning, t("fabric_studio.devops.stop_effect")),
                Line::new(
                    Severity::Info,
                    tf("fabric_studio.devops.run_id", &[("id", run.id.as_str())]),
                ),
            ],
            sending: false,
        };
        self.open_devops_confirm(confirm, window, cx);
    }

    fn schedule_at(&self, ix: usize) -> Option<StoredSchedule> {
        self.panels
            .devops
            .jobs
            .schedules
            .ready()?
            .items
            .get(ix)
            .cloned()
    }

    fn edit_schedule(
        &mut self,
        existing: Option<StoredSchedule>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (editor, texts) = form_for(existing.as_ref(), Utc::now());
        let jobs = &mut self.panels.devops.jobs;
        jobs.editor = Some(editor);
        jobs.fields.write(texts, window, cx);
        cx.notify();
    }

    fn ask_save_schedule(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((item, job_type)) = self.job_item() else {
            return;
        };
        let jobs = &self.panels.devops.jobs;
        let (Some(editor), Some(schedules)) = (&jobs.editor, jobs.schedules.ready()) else {
            return;
        };
        let name = item.display_name.as_str();
        let planned = draft(editor, &jobs.fields.read(cx)).and_then(|draft| {
            let (plan, action) = match &editor.existing {
                Some(existing) => (
                    plan_update(existing, name, &draft),
                    Action::ChangeSchedule(existing.clone()),
                ),
                None => (
                    plan_create(&item.key, name, job_type, schedules.items.len(), &draft),
                    Action::NewSchedule {
                        key: item.key.clone(),
                        job_type: job_type.to_string(),
                        existing: schedules.items.len(),
                    },
                ),
            };
            let plan = plan.map_err(|p| problem_text(&p))?;
            let title = if editor.existing.is_some() {
                "fabric_studio.devops.schedule_edit_title"
            } else {
                "fabric_studio.devops.schedule_new_title"
            };
            let mut lines = draft_lines(&draft, Utc::now());
            lines.extend(editor.existing.as_ref().and_then(parameters_lost_line));
            Ok(Confirm {
                plan,
                action,
                title: tf(title, &[("item", name)]),
                button: t("fabric_studio.devops.schedule_save"),
                lines,
                sending: false,
            })
        });
        match planned {
            Ok(confirm) => self.open_devops_confirm(confirm, window, cx),
            Err(why) => {
                self.panels.devops.outcome = Some(Line::new(Severity::Warning, why));
                cx.notify();
            }
        }
    }

    fn ask_toggle_schedule(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let (Some((item, _)), Some(schedule)) = (self.job_item(), self.schedule_at(ix)) else {
            return;
        };
        let enable = !schedule.parsed.enabled;
        let title = if enable {
            "fabric_studio.devops.schedule_on_title"
        } else {
            "fabric_studio.devops.schedule_off_title"
        };
        let button = if enable {
            "fabric_studio.devops.schedule_turn_on"
        } else {
            "fabric_studio.devops.schedule_turn_off"
        };
        let mut lines = vec![Line::new(
            Severity::Info,
            schedule_words(&schedule.parsed.config),
        )];
        if enable
            && ScheduleDraft::from_schedule(&schedule.parsed)
                .is_some_and(|d| starts_in_the_past(&d, Utc::now()))
        {
            lines.push(Line::new(
                Severity::Warning,
                t("fabric_studio.devops.schedule_past_start"),
            ));
        }
        lines.extend(parameters_lost_line(&schedule));
        let confirm = Confirm {
            plan: plan_set_enabled(&schedule, &item.display_name, enable),
            title: tf(title, &[("item", item.display_name.as_str())]),
            button: t(button),
            lines,
            action: Action::ChangeSchedule(schedule),
            sending: false,
        };
        self.open_devops_confirm(confirm, window, cx);
    }

    fn ask_delete_schedule(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let (Some((item, _)), Some(schedule)) = (self.job_item(), self.schedule_at(ix)) else {
            return;
        };
        let confirm = Confirm {
            plan: plan_delete(&schedule, &item.display_name),
            title: tf(
                "fabric_studio.devops.schedule_delete_title",
                &[("item", item.display_name.as_str())],
            ),
            button: t("fabric_studio.devops.schedule_delete"),
            lines: vec![
                Line::new(Severity::Info, schedule_words(&schedule.parsed.config)),
                Line::new(
                    Severity::Warning,
                    t("fabric_studio.devops.schedule_delete_effect"),
                ),
            ],
            action: Action::ChangeSchedule(schedule),
            sending: false,
        };
        self.open_devops_confirm(confirm, window, cx);
    }

    // ---- drawing ----------------------------------------------------------

    pub(super) fn render_jobs(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let jobs = &self.panels.devops.jobs;
        let busy = jobs.runs.is_loading();
        let picked = self.job_item();
        let bar = toolbar()
            .child(self.devops_workspace_picker())
            .child(
                div().w(s(320.0)).child(
                    Select::new(&self.panels.devops.item_picker)
                        .small()
                        .menu_width(s(420.0))
                        .placeholder(t("fabric_studio.devops.jobs_pick_item")),
                ),
            )
            .child(
                Button::new("fabric-jobs-reload")
                    .small()
                    .outline()
                    .label(t("fabric_studio.devops.jobs_reload"))
                    .disabled(busy || picked.is_none())
                    .on_click(cx.listener(|this, _, _, cx| this.load_job_item(cx))),
            );
        let mut body = page("fabric-jobs-page");
        match picked {
            Some((item, _)) => {
                if runnable_job_type(&item.item_type).is_some() {
                    body = body.child(self.render_start(&item, cx));
                }
                body = body
                    .child(self.render_job_runs(cx))
                    .child(self.render_job_schedules(cx));
            }
            None => body = body.child(hint(t("fabric_studio.devops.jobs_none_picked"))),
        }
        let body = body.child(self.render_sessions(cx));
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(bar)
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }

    fn render_start(&self, item: &Item, cx: &mut Context<Self>) -> Div {
        div()
            .flex()
            .flex_col()
            .gap(s(6.0))
            .child(heading(tf(
                "fabric_studio.devops.run_heading",
                &[("item", item.display_name.as_str())],
            )))
            .child(
                div()
                    .max_w(s(560.0))
                    .child(Textarea::new(&self.panels.devops.jobs.parameters)),
            )
            .child(hint(t("fabric_studio.devops.run_parameters_hint")))
            .child(
                div().flex().child(
                    Button::new("fabric-jobs-start")
                        .small()
                        .primary()
                        .icon(Icon::empty().path(AppIcon::Play.path()))
                        .label(t("fabric_studio.devops.run_ask"))
                        .on_click(cx.listener(|this, _, window, cx| this.ask_start(window, cx))),
                ),
            )
    }

    fn render_job_runs(&self, cx: &mut Context<Self>) -> Div {
        let block = div()
            .flex()
            .flex_col()
            .gap(s(4.0))
            .child(heading(t("fabric_studio.devops.runs_heading")));
        let runs = match &self.panels.devops.jobs.runs {
            Load::NotLoaded => return block,
            Load::Loading => return block.child(hint(t("fabric_studio.devops.reading"))),
            Load::Failed(f) => {
                return block.child(render_line(&Line::new(Severity::Error, failure_line(f))));
            }
            Load::Ready(runs) if runs.is_empty() => {
                return block.child(hint(t("fabric_studio.devops.runs_none")));
            }
            Load::Ready(runs) => runs,
        };
        let rows = runs.iter().take(RUNS_SHOWN).enumerate().map(|(ix, run)| {
            let active = matches!(run.status, JobStatus::NotStarted | JobStatus::InProgress);
            let id = run.id.clone();
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(s(10.0))
                .min_h(s(28.0))
                .child(status_glyph(&run.status, false))
                .child(div().w(s(150.0)).child(status_label(&run.status)))
                .child(
                    div().w(s(170.0)).child(
                        run.start
                            .map_or_else(|| t("fabric_studio.runs.not_started"), utc),
                    ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .text_ellipsis()
                        .text_color(Theme::text_dim())
                        .child(run.failure_message.clone().unwrap_or_default()),
                )
                .when(active, |d| {
                    d.child(
                        Button::new(("fabric-jobs-stop", ix))
                            .xsmall()
                            .outline()
                            .label(t("fabric_studio.devops.stop_ask"))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.ask_cancel(&id, window, cx)
                            })),
                    )
                })
        });
        let more = (runs.len() > RUNS_SHOWN).then(|| hint(t("fabric_studio.devops.runs_more")));
        block.children(rows).children(more)
    }

    fn render_job_schedules(&self, cx: &mut Context<Self>) -> Div {
        let jobs = &self.panels.devops.jobs;
        let block = div()
            .flex()
            .flex_col()
            .gap(s(6.0))
            .child(heading(t("fabric_studio.devops.schedules_heading")));
        let schedules = match &jobs.schedules {
            Load::NotLoaded => return block,
            Load::Loading => return block.child(hint(t("fabric_studio.devops.reading"))),
            Load::Failed(f) => {
                return block.child(render_line(&Line::new(Severity::Error, failure_line(f))));
            }
            Load::Ready(schedules) => schedules,
        };
        let none = schedules
            .items
            .is_empty()
            .then(|| hint(t("fabric_studio.devops.schedules_none")));
        let rows = schedules
            .items
            .iter()
            .enumerate()
            .map(|(ix, schedule)| self.render_schedule_row(ix, schedule, cx))
            .collect::<Vec<_>>();
        let partial = (!schedules.complete).then(|| {
            render_line(&Line::new(
                Severity::Warning,
                t("fabric_studio.devops.schedules_partial"),
            ))
        });
        let full = schedules.items.len() >= MAX_SCHEDULES;
        let add = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(s(8.0))
            .child(
                Button::new("fabric-schedule-add")
                    .small()
                    .outline()
                    .label(t("fabric_studio.devops.schedule_add"))
                    .disabled(full || !schedules.complete || jobs.editor.is_some())
                    .on_click(
                        cx.listener(|this, _, window, cx| this.edit_schedule(None, window, cx)),
                    ),
            )
            .when(full, |d| {
                d.child(disabled_reason(t("fabric_studio.devops.schedule_too_many")))
            });
        let form = jobs
            .editor
            .as_ref()
            .map(|editor| self.render_schedule_form(editor, cx));
        block
            .children(partial)
            .children(none)
            .children(rows)
            .child(add)
            .children(form)
    }

    fn render_schedule_row(
        &self,
        ix: usize,
        schedule: &StoredSchedule,
        cx: &mut Context<Self>,
    ) -> Div {
        let parsed = &schedule.parsed;
        let on = parsed.enabled;
        let editable = can_edit(schedule);
        let window_text = match (parsed.start, parsed.end) {
            (Some(start), Some(end)) => tf(
                "fabric_studio.devops.schedule_window",
                &[
                    ("start", date_text(start).as_str()),
                    ("end", date_text(end).as_str()),
                    ("zone", parsed.time_zone.as_deref().unwrap_or("")),
                ],
            ),
            _ => String::new(),
        };
        let edit = Button::new(("fabric-schedule-edit", ix))
            .xsmall()
            .outline()
            .label(t("fabric_studio.devops.schedule_edit"))
            .disabled(!editable)
            .on_click(cx.listener(move |this, _, window, cx| {
                let schedule = this.schedule_at(ix);
                if schedule.is_some() {
                    this.edit_schedule(schedule, window, cx);
                }
            }));
        let edit = if editable {
            edit
        } else {
            edit.tooltip(t("fabric_studio.devops.schedule_unknown_type"))
        };
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(s(10.0))
            .min_h(s(30.0))
            .child(div().w(s(80.0)).child(t(if on {
                "fabric_studio.schedules.enabled"
            } else {
                "fabric_studio.schedules.disabled"
            })))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(schedule_words(&parsed.config))
                    .child(hint(window_text)),
            )
            .child(
                Button::new(("fabric-schedule-toggle", ix))
                    .xsmall()
                    .outline()
                    .label(t(if on {
                        "fabric_studio.devops.schedule_turn_off"
                    } else {
                        "fabric_studio.devops.schedule_turn_on"
                    }))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.ask_toggle_schedule(ix, window, cx)
                    })),
            )
            .child(edit)
            .child(
                Button::new(("fabric-schedule-delete", ix))
                    .xsmall()
                    .outline()
                    .label(t("fabric_studio.devops.schedule_delete"))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.ask_delete_schedule(ix, window, cx)
                    })),
            )
    }

    fn render_schedule_form(&self, editor: &Editor, cx: &mut Context<Self>) -> Div {
        let f = &self.panels.devops.jobs.fields;
        let view = cx.entity().downgrade();
        let kind = segmented_control(
            "fabric-schedule-kind",
            [
                (Kind::Interval, t("fabric_studio.devops.kind_interval")),
                (Kind::Daily, t("fabric_studio.devops.kind_daily")),
                (Kind::Weekly, t("fabric_studio.devops.kind_weekly")),
                (Kind::Monthly, t("fabric_studio.devops.kind_monthly")),
            ],
            editor.kind,
            move |kind, _w, cx| {
                let _ = view.update(cx, |this, cx| {
                    if let Some(editor) = &mut this.panels.devops.jobs.editor {
                        editor.kind = kind;
                    }
                    cx.notify();
                });
            },
        );
        let row = || div().flex().flex_row().flex_wrap().items_end().gap(s(12.0));
        let field = |label: &str, state: &Entity<InputState>, width: f32| {
            labelled(t(label), Input::new(state).small()).w(s(width))
        };
        let details = match editor.kind {
            Kind::Interval => row().child(field(
                "fabric_studio.devops.schedule_minutes",
                &f.minutes,
                160.0,
            )),
            Kind::Daily => row().child(field(
                "fabric_studio.devops.schedule_times",
                &f.times,
                280.0,
            )),
            Kind::Weekly => row().child(self.render_weekdays(editor, cx)).child(field(
                "fabric_studio.devops.schedule_times",
                &f.times,
                280.0,
            )),
            Kind::Monthly => row()
                .child(field(
                    "fabric_studio.devops.schedule_months",
                    &f.months,
                    160.0,
                ))
                .child(self.render_month_day(editor, cx))
                .when(editor.nth_weekday.is_none(), |d| {
                    d.child(field("fabric_studio.devops.schedule_day", &f.day, 140.0))
                })
                .child(field(
                    "fabric_studio.devops.schedule_times",
                    &f.times,
                    280.0,
                )),
        };
        div()
            .flex()
            .flex_col()
            .gap(s(10.0))
            .p(s(12.0))
            .border_1()
            .border_color(Theme::border())
            .rounded(s(6.0))
            .child(div().child(kind))
            .child(details)
            .child(
                row()
                    .child(field(
                        "fabric_studio.devops.schedule_start",
                        &f.start,
                        180.0,
                    ))
                    .child(field("fabric_studio.devops.schedule_end", &f.end, 180.0))
                    .child(field("fabric_studio.devops.schedule_zone", &f.zone, 260.0)),
            )
            .child(hint(t("fabric_studio.devops.schedule_zone_hint")))
            .child(
                Checkbox::new("fabric-schedule-enabled")
                    .checked(editor.enabled)
                    .label(t("fabric_studio.devops.schedule_enabled"))
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        if let Some(editor) = &mut this.panels.devops.jobs.editor {
                            editor.enabled = *checked;
                        }
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(s(8.0))
                    .child(
                        Button::new("fabric-schedule-save")
                            .small()
                            .primary()
                            .label(t("fabric_studio.devops.schedule_save"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.ask_save_schedule(window, cx)
                            })),
                    )
                    .child(
                        Button::new("fabric-schedule-discard")
                            .small()
                            .outline()
                            .label(t("fabric_studio.devops.cancel"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.panels.devops.jobs.editor = None;
                                cx.notify();
                            })),
                    ),
            )
    }

    fn render_weekdays(&self, editor: &Editor, cx: &mut Context<Self>) -> Div {
        let days = WEEKDAYS.iter().map(|(day, label)| {
            let n = day.num_days_from_monday();
            Checkbox::new(("fabric-schedule-weekday", n as usize))
                .checked(editor.weekdays.contains(&n))
                .label(t(label))
                .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                    if let Some(editor) = &mut this.panels.devops.jobs.editor {
                        if *checked {
                            editor.weekdays.insert(n);
                        } else {
                            editor.weekdays.remove(&n);
                        }
                    }
                    cx.notify();
                }))
        });
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(s(10.0))
            .children(days)
    }

    fn set_nth_weekday(&mut self, value: Option<(u32, Weekday)>, cx: &mut Context<Self>) {
        if let Some(editor) = &mut self.panels.devops.jobs.editor {
            editor.nth_weekday = value;
        }
        cx.notify();
    }

    /// "On a day of the month", or the first to fifth of a weekday.
    fn render_month_day(&self, editor: &Editor, cx: &mut Context<Self>) -> Div {
        let (week, weekday) = editor.nth_weekday.unwrap_or((1, Weekday::Mon));
        let by_weekday = editor.nth_weekday.is_some();
        let mode = Checkbox::new("fabric-schedule-nth")
            .checked(by_weekday)
            .label(t("fabric_studio.devops.schedule_by_weekday"))
            .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                this.set_nth_weekday(checked.then_some((1, Weekday::Mon)), cx)
            }));
        let weeks = (1..=5u32).map(|n| {
            Button::new(("fabric-schedule-week", n as usize))
                .xsmall()
                .ghost()
                .selected(week == n)
                .label(format!("{n}."))
                .on_click(
                    cx.listener(move |this, _, _, cx| this.set_nth_weekday(Some((n, weekday)), cx)),
                )
        });
        let weeks: Vec<Button> = weeks.collect();
        let days: Vec<Button> = WEEKDAYS
            .iter()
            .map(|(day, label)| {
                let day = *day;
                Button::new((
                    "fabric-schedule-nth-day",
                    day.num_days_from_monday() as usize,
                ))
                .xsmall()
                .ghost()
                .selected(weekday == day)
                .label(t(label))
                .on_click(
                    cx.listener(move |this, _, _, cx| this.set_nth_weekday(Some((week, day)), cx)),
                )
            })
            .collect();
        div()
            .flex()
            .flex_col()
            .gap(s(4.0))
            .child(mode)
            .when(by_weekday, |d| {
                d.child(div().flex().flex_row().gap(s(2.0)).children(weeks))
                    .child(div().flex().flex_row().gap(s(2.0)).children(days))
            })
    }

    fn render_sessions(&self, cx: &mut Context<Self>) -> Div {
        let jobs = &self.panels.devops.jobs;
        let block = div()
            .flex()
            .flex_col()
            .gap(s(6.0))
            .child(heading(t("fabric_studio.devops.sessions_heading")))
            .child(
                div().flex().child(primary_or_outline(
                    Button::new("fabric-sessions-load")
                        .small()
                        .label(t("fabric_studio.devops.sessions_load"))
                        .disabled(jobs.sessions.is_loading())
                        .on_click(cx.listener(|this, _, _, cx| this.load_sessions(cx))),
                    false,
                )),
            );
        let sessions = match &jobs.sessions {
            Load::NotLoaded => return block.child(hint(t("fabric_studio.devops.sessions_hint"))),
            Load::Loading => return block.child(hint(t("fabric_studio.devops.reading"))),
            Load::Failed(f) => {
                return block.child(render_line(&Line::new(Severity::Error, failure_line(f))));
            }
            Load::Ready(sessions) => sessions,
        };
        let block = block
            .child(hint(tf(
                "fabric_studio.devops.read_at",
                &[("time", utc(sessions.read_at).as_str())],
            )))
            .children((!sessions.complete).then(|| {
                render_line(&Line::new(
                    Severity::Warning,
                    t("fabric_studio.devops.sessions_partial"),
                ))
            }));
        if sessions.items.is_empty() {
            return block.child(hint(t("fabric_studio.devops.sessions_none")));
        }
        let rows = sessions
            .items
            .iter()
            .map(|l| {
                vec![
                    l.item_name.clone(),
                    item_type_label(&l.item_type),
                    status_label(&l.state),
                    l.submitter.clone().unwrap_or_default(),
                    l.submitted.map(utc).unwrap_or_default(),
                    seconds(l.queued_secs),
                    seconds(l.running_secs),
                    l.cancel_reason.clone().unwrap_or_default(),
                    l.spark_application_id.clone().unwrap_or_default(),
                    l.id.clone(),
                ]
            })
            .collect();
        let grid = text_grid(
            &jobs.session_grid,
            vec![
                (t("fabric_studio.devops.col_item"), 180.0),
                (t("fabric_studio.devops.col_type"), 130.0),
                (t("fabric_studio.devops.col_state"), 110.0),
                (t("fabric_studio.devops.col_submitter"), 180.0),
                (t("fabric_studio.devops.col_submitted"), 160.0),
                (t("fabric_studio.devops.col_queued"), 90.0),
                (t("fabric_studio.devops.col_running"), 90.0),
                (t("fabric_studio.devops.col_cancel_reason"), 220.0),
                (t("fabric_studio.devops.col_spark_app"), 240.0),
                (t("fabric_studio.devops.col_session"), 280.0),
            ],
            rows,
            cx,
        );
        block.child(div().h(s(280.0)).children(grid))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> DateTime<Utc> {
        "2026-12-27T10:00:00Z".parse().unwrap()
    }

    #[test]
    fn opening_and_saving_a_schedule_changes_nothing() {
        for schedule in sqlly_fabric::devops::sample::schedules(now()) {
            if !can_edit(&schedule) {
                continue;
            }
            let (editor, texts) = form_for(Some(&schedule), now());
            let before = ScheduleDraft::from_schedule(&schedule.parsed).unwrap();
            assert_eq!(draft(&editor, &texts).unwrap(), before);
        }
    }

    #[test]
    fn a_new_schedule_starts_in_the_future_and_bad_text_is_named() {
        let (editor, mut texts) = form_for(None, now());
        let ok = draft(&editor, &texts).unwrap();
        assert!(!starts_in_the_past(&ok, now()));
        texts.times = "25:99".into();
        assert!(draft(&editor, &texts).is_err());
        texts.times = "06:00".into();
        texts.start = "2020-01-01 00:00".into();
        let past = draft(&editor, &texts).unwrap();
        assert!(starts_in_the_past(&past, now()));
        assert!(
            draft_lines(&past, now())
                .iter()
                .any(|l| l.tone == Severity::Warning)
        );
    }
}
