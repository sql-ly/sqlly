//! pg_cron: jobs, their runs, and an editor whose changes open as scripts.

use gpui::prelude::*;
use gpui::{Context, Entity, Render, Window};
use gpui_component::Disableable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{InputState, Textarea, TextareaState};
use sqlly_core::{CellValue, ConnectionProfile};
use sqlly_services::pg_cockpit::ExtVersion;
use sqlly_services::pg_cockpit::cron::{
    CronHome, CronJob, CronRun, JobDraft, JobProblem, LISTED_RUNS, MissingRights, PURGE_SCRIPT,
    RECENT_RUNS, SEARCHED_RUNS, VERSION_SQL, active_script, create_script, edit_script,
    has_history, in_database, jobs_sql, read_jobs, read_missing_rights, read_runs, read_version,
    runs_sql, unschedule_script,
};

use super::super::kit::{self, CancelOnDrop, Load};
use super::ui::Choice;
use super::{Target, ui};
use crate::localization;

struct Editor {
    /// `None`: a new job.
    job: Option<CronJob>,
    name: Entity<InputState>,
    schedule: Entity<InputState>,
    command: Entity<TextareaState>,
    database: Choice,
    problem: Option<String>,
}

struct Jobs {
    version: ExtVersion,
    missing: MissingRights,
    list: Vec<CronJob>,
    truncated: bool,
}

pub(super) struct JobsPane {
    target: Target,
    databases: Vec<String>,
    /// The database pg_cron is looked for in.
    home: Choice,
    /// `Ready(None)`: pg_cron is not in that database.
    jobs: Load<Option<Jobs>>,
    grid: ui::Grid,
    runs: Load<Vec<CronRun>>,
    runs_of: Option<i64>,
    runs_grid: ui::Grid,
    editor: Option<Editor>,
    _jobs_work: Option<CancelOnDrop>,
    _runs_work: Option<CancelOnDrop>,
}

fn problem_text(problem: JobProblem) -> String {
    match problem {
        JobProblem::NoCommand => localization::text("workbench.pg_cockpit.jobs.no_command"),
        JobProblem::NoDatabase => localization::text("workbench.pg_cockpit.jobs.no_database"),
        JobProblem::BadSchedule => localization::text("workbench.pg_cockpit.jobs.bad_schedule"),
        JobProblem::NeedsVersion(major, minor) => localization::format(
            "workbench.pg_cockpit.shared.needs_version",
            &[
                ("extension", "pg_cron".to_string()),
                ("version", format!("{major}.{minor}")),
            ],
        ),
        JobProblem::NameTaken => localization::text("workbench.pg_cockpit.jobs.name_taken"),
        JobProblem::NameNeeded => localization::text("workbench.pg_cockpit.jobs.name_needed"),
    }
}

impl JobsPane {
    pub fn new(target: Target, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let env = &target.env;
        let mut databases = env.databases.clone();
        if !databases.contains(&env.database) {
            databases.insert(0, env.database.clone());
        }
        // Without the setting, the documented default.
        let home = if target.installed("pg_cron").is_some() {
            env.database.clone()
        } else {
            env.cron_database
                .clone()
                .unwrap_or_else(|| "postgres".to_string())
        };
        let selected = databases
            .iter()
            .position(|name| *name == home)
            .or_else(|| databases.iter().position(|name| *name == env.database));
        let home = Choice::new(databases.clone(), selected, window, cx).on_pick(
            window,
            cx,
            |this: &mut Self, _, cx| this.load(cx),
        );
        let mut this = Self {
            target,
            databases,
            home,
            jobs: Load::Idle,
            grid: None,
            runs: Load::Idle,
            runs_of: None,
            runs_grid: None,
            editor: None,
            _jobs_work: None,
            _runs_work: None,
        };
        this.load(cx);
        this
    }

    fn home_name(&self, cx: &Context<Self>) -> String {
        self.home
            .name(cx)
            .unwrap_or_else(|| self.target.env.database.clone())
    }

    fn profile(&self, cx: &Context<Self>) -> ConnectionProfile {
        in_database(&self.target.profile, &self.home_name(cx))
    }

    fn open(&self, title: String, script: String, cx: &mut Context<Self>) {
        let profile = self.profile(cx);
        self.target.ctx.open_query(&profile, title, script, cx);
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        self.target.refresh();
        self.jobs = Load::Loading;
        self.grid = None;
        self.editor = None;
        self.runs = Load::Idle;
        self.runs_of = None;
        self.runs_grid = None;
        self._runs_work = None;
        let read = kit::run_read(
            &self.target.ctx,
            &self.profile(cx),
            VERSION_SQL,
            cx,
            |this: &mut Self, result, cx| match result {
                Ok(table) => match read_version(&table) {
                    Some(version) => this.load_jobs(version, read_missing_rights(&table), cx),
                    None => this.jobs = Load::Ready(None),
                },
                Err(error) => this.jobs = Load::Error(error),
            },
        );
        self._jobs_work = Some(read);
    }

    fn load_jobs(&mut self, version: ExtVersion, missing: MissingRights, cx: &mut Context<Self>) {
        let read = kit::run_read(
            &self.target.ctx,
            &self.profile(cx),
            jobs_sql(version),
            cx,
            move |this: &mut Self, result, cx| match result {
                Ok(table) => {
                    let list = read_jobs(&table);
                    this.grid = jobs_grid(&list, cx);
                    this.jobs = Load::Ready(Some(Jobs {
                        version,
                        missing,
                        list,
                        truncated: table.truncated,
                    }));
                }
                Err(error) => this.jobs = Load::Error(error),
            },
        );
        self._jobs_work = Some(read);
    }

    fn load_runs(&mut self, job: i64, cx: &mut Context<Self>) {
        self.target.refresh();
        self.runs = Load::Loading;
        self.runs_of = Some(job);
        self.runs_grid = None;
        let read = kit::run_read(
            &self.target.ctx,
            &self.profile(cx),
            runs_sql(job),
            cx,
            |this: &mut Self, result, cx| {
                this.runs = match result {
                    Ok(table) => {
                        let runs = read_runs(&table, &kit::error_mask(&this.target.profile));
                        this.runs_grid = runs_grid(&runs, cx);
                        Load::Ready(runs)
                    }
                    Err(error) => Load::Error(error),
                };
            },
        );
        self._runs_work = Some(read);
    }

    fn edit(&mut self, job: Option<CronJob>, window: &mut Window, cx: &mut Context<Self>) {
        let mut databases = self.databases.clone();
        let database = job
            .as_ref()
            .map_or_else(|| self.home_name(cx), |job| job.database.clone());
        if !databases.contains(&database) {
            databases.push(database.clone());
        }
        let selected = databases.iter().position(|name| *name == database);
        let (name, schedule, command) = match &job {
            Some(job) => (
                job.name.clone().unwrap_or_default(),
                job.schedule.clone(),
                job.command.clone(),
            ),
            None => (String::new(), "0 3 * * *".to_string(), String::new()),
        };
        self.editor = Some(Editor {
            job,
            name: ui::text_input(&name, window, cx),
            schedule: ui::text_input(&schedule, window, cx),
            command: cx.new(|cx| {
                TextareaState::new(window, cx)
                    .auto_grow(4, 14)
                    .default_value(command)
            }),
            database: Choice::new(databases, selected, window, cx),
            problem: None,
        });
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let home = self.home_name(cx);
        let (Some(editor), Load::Ready(Some(jobs))) = (&self.editor, &self.jobs) else {
            return;
        };
        let draft = JobDraft {
            name: ui::input_text(&editor.name, cx),
            schedule: ui::input_text(&editor.schedule, cx),
            command: editor.command.read(cx).value().to_string(),
            database: editor.database.name(cx).unwrap_or_default(),
        };
        let place = CronHome {
            version: jobs.version,
            database: &home,
        };
        let script = match &editor.job {
            Some(job) => edit_script(job, &draft, place),
            None => {
                // A name is taken only among the jobs of one role.
                let own: Vec<CronJob> = jobs
                    .list
                    .iter()
                    .filter(|job| job.role == self.target.env.role)
                    .cloned()
                    .collect();
                create_script(&draft, place, &own).map(Some)
            }
        };
        let problem = match script {
            Ok(Some(script)) => {
                self.open("pg_cron".to_string(), script, cx);
                None
            }
            Ok(None) => Some(localization::text("workbench.pg_cockpit.shared.no_change")),
            Err(problem) => Some(problem_text(problem)),
        };
        if let Some(editor) = &mut self.editor {
            editor.problem = problem;
        }
    }

    /// That the script will be refused, when the server said so.
    fn no_right(&self, function: &str) -> gpui::Div {
        ui::warning(localization::format(
            "workbench.pg_cockpit.jobs.no_execute_right",
            &[
                ("role", self.target.env.role.as_str()),
                ("function", function),
            ],
        ))
    }

    fn editor_view(&self, editor: &Editor, cx: &mut Context<Self>) -> gpui::Div {
        let elsewhere = editor.job.is_none()
            && editor
                .database
                .name(cx)
                .is_some_and(|name| name != self.home_name(cx));
        let refused = elsewhere
            && matches!(&self.jobs, Load::Ready(Some(jobs)) if jobs.missing.schedule_in_database);
        let title = match &editor.job {
            Some(job) => localization::format(
                "workbench.pg_cockpit.jobs.edit_job",
                &[("id", job.id.to_string())],
            ),
            None => localization::text("workbench.pg_cockpit.jobs.new_job"),
        };
        ui::column()
            .child(ui::heading(title))
            .child(
                ui::row()
                    // pg_cron cannot rename a job.
                    .children(
                        editor
                            .job
                            .is_none()
                            .then(|| ui::labeled_input(ui::name_label(), &editor.name)),
                    )
                    .child(ui::labeled_input(
                        localization::text("workbench.pg_cockpit.jobs.schedule"),
                        &editor.schedule,
                    ))
                    .child(ui::labeled(
                        localization::text("workbench.pg_cockpit.jobs.runs_in"),
                        editor.database.view(),
                    )),
            )
            .child(ui::note(localization::format(
                "workbench.pg_cockpit.jobs.schedule_help",
                &[(
                    "timezone",
                    self.target.env.cron_timezone.clone().unwrap_or_else(|| {
                        localization::text("workbench.pg_cockpit.jobs.default_timezone")
                    }),
                )],
            )))
            .child(
                ui::labeled(
                    localization::text("workbench.pg_cockpit.jobs.command"),
                    Textarea::new(&editor.command)
                        .font_family(crate::theme::Theme::editor_font_family()),
                )
                .w_full(),
            )
            .children(refused.then(|| self.no_right("cron.schedule_in_database")))
            .children(editor.problem.clone().map(ui::problem))
            .child(
                ui::row()
                    .child(
                        Button::new("pg-cockpit-job-save")
                            .primary()
                            .label(ui::create_script_label())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.save(cx);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("pg-cockpit-job-cancel")
                            .label(ui::cancel_label())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.editor = None;
                                cx.notify();
                            })),
                    ),
            )
    }

    fn job_view(&self, job: &CronJob, jobs: &Jobs, cx: &mut Context<Self>) -> gpui::Div {
        let version = jobs.version;
        let (edited, removed, opened) = (job.clone(), job.clone(), job.clone());
        let switch = active_script(job, !job.active, version);
        let id = job.id;
        let title = job.name.clone().unwrap_or_else(|| job.id.to_string());
        let switch_title = title.clone();
        ui::column()
            .child(ui::heading(title.clone()))
            .child(ui::code(job.command.clone()))
            .children(
                jobs.missing
                    .alter_job
                    .then(|| self.no_right("cron.alter_job")),
            )
            .child(
                ui::row()
                    .child(
                        Button::new("pg-cockpit-job-edit")
                            .label(ui::edit_label())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.edit(Some(edited.clone()), window, cx);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("pg-cockpit-job-switch")
                            .label(localization::text(if job.active {
                                "workbench.pg_cockpit.jobs.pause"
                            } else {
                                "workbench.pg_cockpit.jobs.resume"
                            }))
                            .disabled(switch.is_err())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Ok(script) = &switch {
                                    this.open(switch_title.clone(), script.clone(), cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("pg-cockpit-job-remove")
                            .label(localization::text("workbench.pg_cockpit.jobs.unschedule"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open(title.clone(), unschedule_script(&removed), cx);
                            })),
                    )
                    .child(
                        Button::new("pg-cockpit-job-command")
                            .label(localization::text("workbench.pg_cockpit.jobs.open_command"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let profile = in_database(&this.target.profile, &opened.database);
                                this.target.ctx.open_query(
                                    &profile,
                                    opened.id.to_string(),
                                    opened.command.clone(),
                                    cx,
                                );
                            })),
                    )
                    .children(has_history(version).then(|| {
                        Button::new("pg-cockpit-job-runs")
                            .label(localization::text("workbench.pg_cockpit.jobs.show_runs"))
                            .disabled(self.runs.is_loading())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.load_runs(id, cx);
                                cx.notify();
                            }))
                    })),
            )
    }

    fn runs_view(&self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let job = self.runs_of?;
        let view = ui::column().child(ui::heading(localization::format(
            "workbench.pg_cockpit.jobs.runs_of",
            &[("id", job.to_string())],
        )));
        Some(match &self.runs {
            Load::Idle => return None,
            Load::Loading => view.child(kit::loading()),
            Load::Error(error) => view.child(kit::error_block(error)),
            Load::Ready(runs) => {
                let limits = localization::format(
                    "workbench.pg_cockpit.jobs.runs_basis",
                    &[
                        ("listed", localization::count(LISTED_RUNS)),
                        ("searched", localization::count(SEARCHED_RUNS)),
                    ],
                );
                let view = view.child(ui::note(limits));
                if runs.is_empty() {
                    view.child(ui::note(localization::text(
                        "workbench.pg_cockpit.jobs.no_runs",
                    )))
                } else {
                    view.children(ui::grid_view(&self.runs_grid, 240.0)).child(
                        ui::row().child(
                            Button::new("pg-cockpit-job-purge")
                                .label(localization::text("workbench.pg_cockpit.jobs.purge"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.open("pg_cron".to_string(), PURGE_SCRIPT.to_string(), cx);
                                })),
                        ),
                    )
                }
            }
        })
    }
}

fn jobs_grid(list: &[CronJob], cx: &mut Context<JobsPane>) -> ui::Grid {
    let rows = list
        .iter()
        .map(|job| {
            vec![
                CellValue::I64(job.id),
                ui::optional(job.name.clone()),
                ui::string(job.schedule.clone()),
                ui::string(job.command.clone()),
                ui::string(job.database.clone()),
                ui::string(job.role.clone()),
                ui::string(ui::yes_no(job.active)),
                ui::optional(job.last_status.clone()),
                ui::optional(job.last_start.clone()),
            ]
        })
        .collect();
    let table = ui::table(
        vec![
            "ID".to_string(),
            ui::name_label(),
            localization::text("workbench.pg_cockpit.jobs.schedule"),
            localization::text("workbench.pg_cockpit.jobs.command"),
            localization::text("workbench.pg_cockpit.jobs.runs_in"),
            localization::text("workbench.pg_cockpit.shared.role"),
            localization::text("workbench.pg_cockpit.jobs.active"),
            localization::text("workbench.pg_cockpit.jobs.last_status"),
            localization::text("workbench.pg_cockpit.jobs.last_start"),
        ],
        rows,
    );
    ui::grid(&table, cx)
}

fn runs_grid(runs: &[CronRun], cx: &mut Context<JobsPane>) -> ui::Grid {
    let rows = runs
        .iter()
        .map(|run| {
            vec![
                ui::optional(run.started.clone()),
                ui::string(run.status.clone()),
                ui::optional(run.duration_ms.map(crate::number_format::millis)),
                ui::string(run.message.clone()),
            ]
        })
        .collect();
    let table = ui::table(
        vec![
            localization::text("workbench.pg_cockpit.jobs.started"),
            localization::text("workbench.pg_cockpit.jobs.status"),
            localization::text("workbench.pg_cockpit.jobs.duration"),
            localization::text("workbench.pg_cockpit.jobs.message"),
        ],
        rows,
    );
    ui::grid(&table, cx)
}

impl Render for JobsPane {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ready = matches!(self.jobs, Load::Ready(Some(_)));
        let body = ui::column().child(
            ui::row()
                .child(ui::labeled(
                    localization::text("workbench.pg_cockpit.jobs.home"),
                    self.home.view(),
                ))
                .child(
                    Button::new("pg-cockpit-jobs-reload")
                        .label(ui::reload_label())
                        .disabled(self.jobs.is_loading())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.load(cx);
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("pg-cockpit-job-new")
                        .label(localization::text("workbench.pg_cockpit.jobs.new_job"))
                        .disabled(!ready)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.edit(None, window, cx);
                            cx.notify();
                        })),
                ),
        );
        let jobs = match &self.jobs {
            Load::Ready(Some(jobs)) => jobs,
            Load::Ready(None) => {
                return body.child(ui::note(localization::format(
                    "workbench.pg_cockpit.jobs.not_here",
                    &[("database", self.home_name(cx))],
                )));
            }
            Load::Error(error) => return body.child(kit::error_block(error)),
            _ => return body.child(kit::loading()),
        };
        let picked = ui::selected(&self.grid, cx).and_then(|i| jobs.list.get(i));
        let body = body
            .when(!self.target.env.superuser, |body| {
                body.child(ui::note(localization::text(
                    "workbench.pg_cockpit.jobs.own_only",
                )))
            })
            .when(jobs.truncated, |body| {
                body.child(ui::warning(ui::truncated_warning()))
            });
        let body = if jobs.list.is_empty() {
            body.child(ui::note(localization::text(
                "workbench.pg_cockpit.jobs.none",
            )))
        } else {
            body.children(ui::grid_view(&self.grid, 220.0)).when(
                has_history(jobs.version),
                |body| {
                    body.child(ui::note(localization::format(
                        "workbench.pg_cockpit.jobs.last_basis",
                        &[("searched", localization::count(RECENT_RUNS))],
                    )))
                },
            )
        };
        let details = picked.map(|job| self.job_view(job, jobs, cx));
        let editor = self
            .editor
            .as_ref()
            .map(|editor| self.editor_view(editor, cx));
        let runs = self.runs_view(cx);
        body.children(details).children(editor).children(runs)
    }
}
