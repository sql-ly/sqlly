//! `sqlly-cli fabric devops`: git status and sync, deployment checks, jobs
//! and schedules. A command that changes something prints what it would do
//! and sends it only with `--yes`; one that can lose data also needs the
//! target's name in `--confirm-name`.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, NaiveDateTime, NaiveTime, Utc, Weekday};
use clap::{Args, Subcommand, ValueEnum};
use sqlly_fabric::deployment::stage_assignments;
use sqlly_fabric::devops::deploy::{DeployRefusal, DeployReview, plan_deploy};
use sqlly_fabric::devops::git::{
    Badge, ChangeKind, ConflictPolicy, FileSelection, GitRefusal, MAX_COMMENT_CHARS, Selection,
    SyncStatus, plan_commit, plan_update, update_effects,
};
use sqlly_fabric::devops::report::{self, Report, pick, schedule_words, stage_pair};
use sqlly_fabric::devops::runs::{
    StartOutcome, parse_parameters, plan_cancel, plan_start, runnable_job_type,
};
use sqlly_fabric::devops::schedule_edit::{
    ScheduleDraft, ScheduleProblem, StoredSchedule, plan_create, plan_delete, plan_set_enabled,
    plan_update as plan_schedule_update,
};
use sqlly_fabric::devops::{
    Coverage, SendError, failed_after_start, may_have_been_applied, sample, variables,
};
use sqlly_fabric::rest::{ApiError, FabricClient};
use sqlly_fabric::sample::sample_tenant;
use sqlly_fabric::schedules::{
    ItemSchedule, MonthlyOccurrence, ScheduleConfig, schedule_job_types, time_zone,
};
use sqlly_fabric::write_plan::{ConfirmError, Confirmation, ConfirmedWrite, WritePlan};
use sqlly_fabric::{Item, ItemType, Workspace};

use super::{CmdContext, OutputFormat, ReqwestTransport, TokioSleeper, require_token};

#[derive(Args, Debug)]
pub struct DevopsArgs {
    #[command(subcommand)]
    command: DevopsCommand,
}

#[derive(Args, Debug)]
struct Confirm {
    /// Send the change. Without it the command only shows what it would do.
    #[arg(long)]
    yes: bool,
}

#[derive(Args, Debug)]
struct ConfirmHigh {
    /// Send the change. Without it the command only shows what it would do.
    #[arg(long)]
    yes: bool,
    /// The target's name as the dry run shows it, needed when the change can
    /// lose data.
    #[arg(long)]
    confirm_name: Option<String>,
}

#[derive(Args, Debug)]
struct ItemArgs {
    /// Workspace name or id.
    #[arg(long)]
    workspace: String,
    /// Item name or id.
    #[arg(long)]
    item: String,
}

#[derive(Args, Debug)]
struct DeployArgs {
    /// Deployment pipeline name or id.
    #[arg(long)]
    pipeline: String,
    /// Stage to deploy from, by name or id; the first stage if left out.
    #[arg(long)]
    from: Option<String>,
    /// Item to deploy, by name or id. Repeat for more.
    #[arg(long = "item", required_unless_present = "all", conflicts_with = "all")]
    items: Vec<String>,
    /// Deploy every item of the stage.
    #[arg(long)]
    all: bool,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Prefer {
    Git,
    Workspace,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Every {
    Interval,
    Daily,
    Weekly,
    Monthly,
}

#[derive(Args, Debug)]
struct ScheduleArgs {
    #[arg(long, value_enum)]
    every: Every,
    /// Minutes between runs, for `--every interval`.
    #[arg(long, required_if_eq("every", "interval"))]
    minutes: Option<u32>,
    /// Times of day such as `06:00,18:00`.
    #[arg(long, value_delimiter = ',')]
    times: Vec<String>,
    /// Weekdays such as `mon,fri`, for `--every weekly`.
    #[arg(long, value_delimiter = ',')]
    weekdays: Vec<String>,
    /// Months between runs, for `--every monthly`.
    #[arg(long, default_value_t = 1)]
    months: u32,
    /// Day of the month, for `--every monthly`.
    #[arg(long, default_value_t = 1)]
    day: u32,
    /// Start in the schedule's time zone, `2027-01-31T06:00`. With a past
    /// start Fabric may run the job at once.
    #[arg(long)]
    start: String,
    /// End in the schedule's time zone, `2027-12-31T00:00`.
    #[arg(long)]
    end: String,
    /// Windows time zone id, such as `Central Standard Time`. Left out, a new
    /// schedule is in UTC and an updated one keeps its zone.
    #[arg(long)]
    time_zone: Option<String>,
    /// Save the schedule turned off. An update keeps it as it is without this.
    #[arg(long)]
    disabled: bool,
}

#[derive(Subcommand, Debug)]
enum DevopsCommand {
    /// Show what differs between a workspace and its Git branch.
    GitStatus {
        /// Workspace name or id.
        #[arg(long)]
        workspace: String,
    },
    /// Commit chosen items, or files of one item, to Git.
    Commit {
        /// Workspace name or id.
        #[arg(long)]
        workspace: String,
        /// Item to commit, by name. Repeat for more.
        #[arg(long = "item", required_unless_present = "all", conflicts_with = "all")]
        items: Vec<String>,
        /// Commit only these files. Needs exactly one `--item`.
        #[arg(long = "file", conflicts_with = "all")]
        files: Vec<String>,
        /// Commit every changed item.
        #[arg(long)]
        all: bool,
        #[arg(long, default_value = "")]
        comment: String,
        #[command(flatten)]
        confirm: Confirm,
    },
    /// Update the whole workspace from Git. This overwrites workspace items.
    Update {
        /// Workspace name or id.
        #[arg(long)]
        workspace: String,
        /// Which side wins for items changed on both.
        #[arg(long, value_enum)]
        prefer: Option<Prefer>,
        #[command(flatten)]
        confirm: ConfirmHigh,
    },
    /// List the tables a deployment may lose data in, and what could not be
    /// checked.
    DeployCheck {
        #[command(flatten)]
        deploy: DeployArgs,
    },
    /// Check and deploy items to the next stage.
    Deploy {
        #[command(flatten)]
        deploy: DeployArgs,
        #[arg(long, default_value = "")]
        note: String,
        #[command(flatten)]
        confirm: ConfirmHigh,
    },
    /// Find Direct Lake models that still read another stage's data.
    ModelSources {
        /// Workspace name or id.
        #[arg(long)]
        workspace: String,
    },
    /// Show library variables, their value in each workspace and who uses
    /// them.
    Variables {
        /// Workspace name or id. Repeat to compare stages.
        #[arg(long = "workspace", required = true)]
        workspaces: Vec<String>,
    },
    /// Start a pipeline, notebook, Spark job, dataflow or copy job once.
    Run {
        #[command(flatten)]
        item: ItemArgs,
        /// Parameter as `name=value`. Repeat for more.
        #[arg(long = "param")]
        params: Vec<String>,
        #[command(flatten)]
        confirm: Confirm,
    },
    /// List an item's recent runs.
    Runs {
        #[command(flatten)]
        item: ItemArgs,
    },
    /// Stop a run.
    Cancel {
        #[command(flatten)]
        item: ItemArgs,
        #[arg(long)]
        run_id: String,
        #[command(flatten)]
        confirm: Confirm,
    },
    /// List a workspace's Spark sessions.
    SparkSessions {
        /// Workspace name or id.
        #[arg(long)]
        workspace: String,
    },
    /// List an item's schedules.
    Schedules {
        #[command(flatten)]
        item: ItemArgs,
    },
    /// Add a schedule to an item.
    ScheduleCreate {
        #[command(flatten)]
        item: ItemArgs,
        #[command(flatten)]
        schedule: ScheduleArgs,
        #[command(flatten)]
        confirm: Confirm,
    },
    /// Replace one schedule. The item's other schedules stay as they are.
    ScheduleUpdate {
        #[command(flatten)]
        item: ItemArgs,
        #[arg(long)]
        schedule_id: String,
        #[command(flatten)]
        schedule: ScheduleArgs,
        #[command(flatten)]
        confirm: ConfirmHigh,
    },
    /// Turn a schedule on.
    ScheduleEnable {
        #[command(flatten)]
        item: ItemArgs,
        #[arg(long)]
        schedule_id: String,
        #[command(flatten)]
        confirm: ConfirmHigh,
    },
    /// Turn a schedule off.
    ScheduleDisable {
        #[command(flatten)]
        item: ItemArgs,
        #[arg(long)]
        schedule_id: String,
        #[command(flatten)]
        confirm: ConfirmHigh,
    },
    /// Delete a schedule.
    ScheduleDelete {
        #[command(flatten)]
        item: ItemArgs,
        #[arg(long)]
        schedule_id: String,
        #[command(flatten)]
        confirm: ConfirmHigh,
    },
}

type Client<'a> = FabricClient<'a, ReqwestTransport, TokioSleeper>;

fn show(report: &Report, format: OutputFormat) -> String {
    match format {
        OutputFormat::Csv => report.to_csv(),
        OutputFormat::Markdown => report.to_markdown(),
        OutputFormat::Json | OutputFormat::Mermaid | OutputFormat::Slack | OutputFormat::Teams => {
            report.to_json()
        }
    }
}

/// The confirmed write, or the text to print instead of sending it.
fn confirm(
    plan: WritePlan,
    effects: &str,
    yes: bool,
    name: Option<&str>,
    sample: bool,
) -> Result<ConfirmedWrite, String> {
    let high = plan.needs_typed_target();
    let mut text = format!("{}\nTarget: {}\n", effects.trim_end(), plan.target);
    if sample {
        text.push_str("\nThis is the sample tenant, so nothing was sent.");
        return Err(text);
    }
    if !yes {
        text.push_str("\nNothing was sent. Add --yes to do this");
        if high {
            text.push_str(&format!(" and --confirm-name \"{}\"", plan.target));
        }
        text.push('.');
        return Err(text);
    }
    // A name is checked even when none is needed: a wrong one means the
    // command names another target than the user meant.
    let how = match name {
        Some(name) => Confirmation::TypedTarget(name.to_string()),
        None => Confirmation::Accepted,
    };
    let target = plan.target.clone();
    plan.confirm(&how).map_err(|e| match e {
        ConfirmError::NameRequired => {
            format!(
                "{text}\nNothing was sent. This can lose data: add --confirm-name \"{target}\"."
            )
        }
        ConfirmError::NameMismatch => {
            format!("{text}\nNothing was sent. --confirm-name is not \"{target}\".")
        }
    })
}

/// A dry run is a normal result; a `--yes` that could not be honoured is an
/// error, so a script notices.
fn not_sent(text: String, yes: bool, sample: bool) -> Result<String, String> {
    if yes && !sample { Err(text) } else { Ok(text) }
}

fn send_error(e: SendError) -> String {
    match e {
        SendError::Api(ApiError::OperationPending { operation_id }) => format!(
            "Fabric accepted this and was still working on it when SQLLY stopped waiting (operation {}). Check whether it has finished before you start it again.",
            operation_id.as_deref().unwrap_or("unknown")
        ),
        SendError::Api(e) if failed_after_start(&e) => format!(
            "{e}\nFabric had started this, so part of the change may be in place. Check before you try again."
        ),
        SendError::Api(e) if may_have_been_applied(&e) => format!(
            "{e}\nFabric's answer was lost, so the change may have been made. Check before you try again."
        ),
        other => other.to_string(),
    }
}

fn api(e: ApiError) -> String {
    e.to_string()
}

fn git_refusal(refusal: GitRefusal) -> String {
    match refusal {
        GitRefusal::NothingSelected => "nothing is selected".into(),
        GitRefusal::NotCommittable(name) => format!("{name} has nothing to commit"),
        GitRefusal::Conflicts(names) => format!(
            "these items changed in the workspace and in Git: {}. Pick a side with --prefer in `update`",
            names.join(", ")
        ),
        GitRefusal::UpdateFirst(count) => {
            format!("Git has {count} changes this workspace lacks; run `update` first")
        }
        GitRefusal::CommentTooLong(length) => {
            format!("the comment has {length} characters; Fabric accepts {MAX_COMMENT_CHARS}")
        }
        GitRefusal::NothingIncoming => "the workspace already has everything in Git".into(),
        GitRefusal::NoHead => {
            "Fabric named no commit for this workspace, so SQLLY cannot check for newer changes"
                .into()
        }
    }
}

fn deploy_refusal(refusal: DeployRefusal) -> String {
    match refusal {
        DeployRefusal::NothingSelected => "nothing is selected".into(),
        DeployRefusal::TooManyItems(count) => {
            format!("{count} items are too many for one deployment")
        }
        DeployRefusal::NoteTooLong(length) => format!("the note is too long ({length} characters)"),
        DeployRefusal::NotNextStage => "a deployment goes to the next stage only".into(),
        DeployRefusal::NoWorkspace(stage) => format!("stage {stage} has no workspace"),
        DeployRefusal::ItemsGone(count) => {
            format!("{count} of the items are not in the source stage any more")
        }
        DeployRefusal::IncompleteListing => {
            "Fabric did not list every item of a stage, so the check would be incomplete".into()
        }
        DeployRefusal::Api(e) => e.to_string(),
    }
}

fn schedule_problem(problem: ScheduleProblem) -> String {
    match problem {
        ScheduleProblem::EndNotAfterStart => "--end must be after --start",
        ScheduleProblem::UnknownTimeZone => "--time-zone is not a time zone SQLLY knows",
        ScheduleProblem::BadInterval => "--minutes is out of range",
        ScheduleProblem::BadTimes => "--times needs between 1 and 100 different times",
        ScheduleProblem::NoWeekdays => "--weekdays needs at least one day",
        ScheduleProblem::BadMonths => "--months or --day is out of range",
        ScheduleProblem::UnknownType => "SQLLY cannot edit this kind of schedule",
        ScheduleProblem::TooManySchedules => "the item already has 20 schedules",
    }
    .to_string()
}

fn selection(
    status: &SyncStatus,
    items: &[String],
    files: &[String],
    all: bool,
) -> Result<Selection, String> {
    if all {
        return Ok(status
            .with_badge(Badge::Workspace)
            .map(|c| (c.key(), FileSelection::WholeItem))
            .collect());
    }
    if !files.is_empty() && items.len() != 1 {
        return Err("--file needs exactly one --item".into());
    }
    let files: BTreeSet<String> = files.iter().cloned().collect();
    let mut out = Selection::new();
    for wanted in items {
        let change = pick("changed item", &status.changes, wanted, |c| {
            (c.object_id.as_deref().unwrap_or(""), c.name.as_str())
        })?;
        let what = if files.is_empty() {
            FileSelection::WholeItem
        } else {
            FileSelection::Files(files.clone())
        };
        out.insert(change.key(), what);
    }
    Ok(out)
}

fn commit_effects(status: &SyncStatus, selection: &Selection) -> String {
    let mut out = String::from(
        "This commits to Git what these items contain when it is sent, not when they were listed:\n",
    );
    for change in &status.changes {
        match selection.get(&change.key()) {
            None => {}
            Some(FileSelection::WholeItem) if change.workspace == Some(ChangeKind::Deleted) => {
                out.push_str(&format!("  {} (deletes it from Git)\n", change.name));
            }
            Some(FileSelection::WholeItem) => out.push_str(&format!("  {}\n", change.name)),
            Some(FileSelection::Files(files)) => {
                for file in files {
                    out.push_str(&format!("  {}: {file}\n", change.name));
                }
            }
        }
    }
    out
}

fn update_text(status: &SyncStatus, policy: Option<ConflictPolicy>) -> String {
    let effects = update_effects(status, policy);
    let mut out = String::from(
        "This replaces the whole workspace's item definitions with Git's. Definitions come back, data does not.\n",
    );
    for (title, names) in [
        ("Added", &effects.added),
        ("Overwritten", &effects.overwritten),
        ("Deleted", &effects.deleted),
        ("Changed on both sides", &effects.conflicts),
        (
            "Hold data that may be lost if Fabric recreates tables",
            &effects.data_items,
        ),
    ] {
        if !names.is_empty() {
            out.push_str(&format!("{title}: {}\n", names.join(", ")));
        }
    }
    if !effects.conflicts.is_empty() {
        out.push_str(match policy {
            Some(ConflictPolicy::PreferGit) => {
                "Git wins: the workspace's own changes to items changed on both sides are lost.\n"
            }
            Some(ConflictPolicy::PreferWorkspace) => {
                "The workspace wins: items changed on both sides stay as they are here.\n"
            }
            None => "",
        });
    }
    out
}

/// What a schedule says when it is saved, and what its start or missing
/// parameters mean.
fn schedule_effects(
    first: &str,
    draft: &ScheduleDraft,
    stored: Option<&StoredSchedule>,
    now: DateTime<Utc>,
) -> String {
    let date = |d: NaiveDateTime| d.format("%Y-%m-%dT%H:%M").to_string();
    let mut out = format!(
        "{first}\nRuns: {}\nFrom {} to {} in {}\nTurned {}\n",
        schedule_words(&draft.config),
        date(draft.start),
        date(draft.end),
        draft.time_zone,
        if draft.enabled { "on" } else { "off" },
    );
    if draft.enabled {
        out.push_str(past_start(Some(draft.start), Some(&draft.time_zone), now));
    }
    if let Some(stored) = stored {
        out.push_str(lost_parameters(stored));
    }
    out
}

fn past_start(
    start: Option<NaiveDateTime>,
    zone: Option<&str>,
    now: DateTime<Utc>,
) -> &'static str {
    let local = match zone.and_then(time_zone) {
        Some(zone) => now.with_timezone(&zone).naive_local(),
        None => now.naive_utc(),
    };
    if start.is_some_and(|s| s <= local) {
        "The start is in the past, so Fabric may run the job at once.\n"
    } else {
        ""
    }
}

fn lost_parameters(stored: &StoredSchedule) -> &'static str {
    if stored.may_lose_parameters() {
        "Fabric did not say whether this schedule passes parameters to its runs. If it does, this change loses them.\n"
    } else {
        ""
    }
}

fn toggle_effects(stored: &StoredSchedule, enable: bool, now: DateTime<Utc>) -> String {
    let s: &ItemSchedule = &stored.parsed;
    let mut out = format!(
        "This turns schedule {} {}.\nRuns: {}\n",
        s.id,
        if enable { "on" } else { "off" },
        schedule_words(&s.config)
    );
    if enable {
        out.push_str(past_start(s.start, s.time_zone.as_deref(), now));
    }
    out.push_str(lost_parameters(stored));
    out
}

fn delete_effects(stored: &StoredSchedule) -> String {
    format!(
        "This deletes schedule {}.\nRuns: {}\n",
        stored.parsed.id,
        schedule_words(&stored.parsed.config)
    )
}

/// What to print after a deployment ended.
fn deployed(review: &DeployReview) -> &'static str {
    if review
        .items
        .iter()
        .any(|i| i.source.item_type == ItemType::Warehouse)
    {
        "Deployed. Fabric skips dropping warehouse tables without an error, so check the target if you removed one."
    } else {
        "Deployed."
    }
}

/// The schedule to save. What an update does not name stays as `stored` has
/// it: whether it is on, and its time zone.
fn draft(args: &ScheduleArgs, stored: Option<&ItemSchedule>) -> Result<ScheduleDraft, String> {
    let zone = match (&args.time_zone, stored) {
        (Some(zone), _) => zone.clone(),
        (None, None) => "UTC".to_string(),
        (None, Some(s)) => s
            .time_zone
            .clone()
            .ok_or("Fabric named no time zone for this schedule; add --time-zone")?,
    };
    let date = |text: &str| {
        ["%Y-%m-%dT%H:%M", "%Y-%m-%dT%H:%M:%S", "%Y-%m-%d %H:%M"]
            .iter()
            .find_map(|f| NaiveDateTime::parse_from_str(text, f).ok())
            .ok_or_else(|| format!("\"{text}\" is not a date like 2027-01-31T06:00"))
    };
    let times: Vec<NaiveTime> = args
        .times
        .iter()
        .map(|text| {
            NaiveTime::parse_from_str(text.trim(), "%H:%M")
                .map_err(|_| format!("\"{text}\" is not a time like 06:00"))
        })
        .collect::<Result<_, _>>()?;
    let config = match args.every {
        Every::Interval => ScheduleConfig::Interval {
            minutes: args.minutes.unwrap_or(0),
        },
        Every::Daily => ScheduleConfig::Daily { times },
        Every::Weekly => ScheduleConfig::Weekly {
            weekdays: args
                .weekdays
                .iter()
                .map(|d| {
                    d.trim()
                        .parse::<Weekday>()
                        .map_err(|_| format!("\"{d}\" is not a weekday like mon"))
                })
                .collect::<Result<_, _>>()?,
            times,
        },
        Every::Monthly => ScheduleConfig::Monthly {
            recurrence: args.months,
            occurrence: MonthlyOccurrence::DayOfMonth(args.day),
            times,
        },
    };
    let draft = ScheduleDraft {
        enabled: !args.disabled && stored.is_none_or(|s| s.enabled),
        config,
        start: date(&args.start)?,
        end: date(&args.end)?,
        time_zone: zone,
    };
    draft.check().map_err(schedule_problem)?;
    Ok(draft)
}

fn job_type(item: &Item) -> Result<&'static str, String> {
    runnable_job_type(&item.item_type)
        .or_else(|| schedule_job_types(&item.item_type).first().copied())
        .ok_or_else(|| {
            format!(
                "{} is a {}, which has no jobs SQLLY can start or schedule",
                item.display_name,
                item.item_type.api_name()
            )
        })
}

pub(crate) async fn run(args: DevopsArgs, ctx: &CmdContext) -> Result<String, String> {
    if ctx.sample {
        return run_sample(args.command, ctx);
    }
    let bearer = require_token(&ctx.token, "--token", "FABRIC_TOKEN")?;
    let transport = ReqwestTransport::new()?;
    let sleeper = TokioSleeper;
    let client = FabricClient::new(&transport, &sleeper, &bearer);
    run_live(args.command, ctx, &client).await
}

async fn live_item(client: &Client<'_>, args: &ItemArgs) -> Result<Item, String> {
    let ws = client.find_workspace(&args.workspace).await?;
    client.find_item(&ws.id, &args.item).await
}

async fn live_review(client: &Client<'_>, args: &DeployArgs) -> Result<DeployReview, String> {
    let (pipeline, source, target) = client
        .find_stages(&args.pipeline, args.from.as_deref())
        .await?;
    let listing = client
        .list_stage_items(&pipeline, &source.id)
        .await
        .map_err(api)?;
    if !listing.complete {
        return Err(deploy_refusal(DeployRefusal::IncompleteListing));
    }
    let ids = deploy_ids(&listing.items, args)?;
    client
        .review_deployment(&pipeline, &source.id, &target.id, &ids)
        .await
        .map_err(deploy_refusal)
}

fn deploy_ids(
    items: &[sqlly_fabric::deployment::StageItem],
    args: &DeployArgs,
) -> Result<BTreeSet<String>, String> {
    if args.all {
        return Ok(items.iter().map(|i| i.item_id.clone()).collect());
    }
    args.items
        .iter()
        .map(|wanted| {
            pick("item", items, wanted, |i| {
                (i.item_id.as_str(), i.display_name.as_str())
            })
            .map(|i| i.item_id.clone())
        })
        .collect()
}

async fn live_schedule(
    client: &Client<'_>,
    args: &ItemArgs,
    schedule_id: &str,
) -> Result<(Item, StoredSchedule), String> {
    let item = live_item(client, args).await?;
    let all = client
        .list_stored_schedules(&item.key, job_type(&item)?)
        .await
        .map_err(api)?;
    let found = find_schedule(&all.items, schedule_id)?;
    Ok((item, found))
}

fn find_schedule(all: &[StoredSchedule], id: &str) -> Result<StoredSchedule, String> {
    all.iter()
        .find(|s| s.parsed.id.eq_ignore_ascii_case(id))
        .cloned()
        .ok_or_else(|| format!("the item has no schedule {id}"))
}

async fn run_live(
    command: DevopsCommand,
    ctx: &CmdContext,
    client: &Client<'_>,
) -> Result<String, String> {
    match command {
        DevopsCommand::GitStatus { workspace } => {
            let ws = client.find_workspace(&workspace).await?;
            let status = client.git_sync_status(&ws.id).await.map_err(api)?;
            Ok(show(&report::git_status(&status), ctx.format))
        }
        DevopsCommand::Commit {
            workspace,
            items,
            files,
            all,
            comment,
            confirm: c,
        } => {
            let ws = client.find_workspace(&workspace).await?;
            let status = client.git_sync_status(&ws.id).await.map_err(api)?;
            let (plan, effects) = commit(&ws, &status, &items, &files, all, &comment)?;
            match confirm(plan, &effects, c.yes, None, false) {
                Err(text) => not_sent(text, c.yes, false),
                Ok(write) => client
                    .send_git_write(write, &ws.id, &status)
                    .await
                    .map(|()| format!("{effects}Committed."))
                    .map_err(send_error),
            }
        }
        DevopsCommand::Update {
            workspace,
            prefer,
            confirm: c,
        } => {
            let ws = client.find_workspace(&workspace).await?;
            let status = client.git_sync_status(&ws.id).await.map_err(api)?;
            let (plan, effects) = update(&ws, &status, prefer)?;
            match confirm(plan, &effects, c.yes, c.confirm_name.as_deref(), false) {
                Err(text) => not_sent(text, c.yes, false),
                Ok(write) => client
                    .send_git_write(write, &ws.id, &status)
                    .await
                    .map(|()| format!("{effects}Updated from Git. Fabric keeps warehouse tables that Git no longer has, without an error."))
                    .map_err(send_error),
            }
        }
        DevopsCommand::DeployCheck { deploy } => {
            let review = live_review(client, &deploy).await?;
            Ok(show(&report::deploy_review(&review), ctx.format))
        }
        DevopsCommand::Deploy {
            deploy,
            note,
            confirm: c,
        } => {
            let review = live_review(client, &deploy).await?;
            let effects = report::deploy_review(&review).to_markdown();
            let plan = plan_deploy(&review, &note).map_err(deploy_refusal)?;
            match confirm(plan, &effects, c.yes, c.confirm_name.as_deref(), false) {
                Err(text) => not_sent(text, c.yes, false),
                Ok(write) => client
                    .send_deployment(write, &review)
                    .await
                    .map(|()| format!("{effects}\n{}", deployed(&review)))
                    .map_err(send_error),
            }
        }
        DevopsCommand::ModelSources { workspace } => {
            let ws = client.find_workspace(&workspace).await?;
            let inv = client.load_inventory(ctx.now).await.map_err(api)?;
            let pipelines = client.load_deployment_inventory(ctx.now).await;
            let stages = match &pipelines {
                Ok(inv) => stage_assignments(inv),
                Err(_) => BTreeMap::new(),
            };
            let (findings, coverage) = client
                .check_model_sources(&ws.id, &inv, &stages, |_, _| {})
                .await;
            let mut out = report::model_sources(&findings, &coverage);
            if let Err(e) = pipelines {
                out.notes.push(format!(
                    "Deployment pipelines could not be read, so other stages were not recognized: {e}"
                ));
            }
            Ok(show(&out, ctx.format))
        }
        DevopsCommand::Variables { workspaces } => {
            let mut found: Vec<(String, String)> = Vec::new();
            for wanted in &workspaces {
                let ws = client.find_workspace(wanted).await?;
                found.push((ws.id, ws.display_name));
            }
            let inv = client.load_inventory(ctx.now).await.map_err(api)?;
            let ids: Vec<String> = found.iter().map(|(id, _)| id.clone()).collect();
            let (rows, coverage) = client.read_variables(&ids, &inv, |_, _| {}).await;
            Ok(show(
                &report::variables(&found, &rows, &coverage),
                ctx.format,
            ))
        }
        DevopsCommand::Run {
            item,
            params,
            confirm: c,
        } => {
            let item = live_item(client, &item).await?;
            let (plan, job_type) = start(&item, &params)?;
            let effects = start_effects(&item, &params);
            match confirm(plan, &effects, c.yes, None, false) {
                Err(text) => not_sent(text, c.yes, false),
                Ok(write) => {
                    let outcome = client
                        .start_job(write, &item.key, job_type)
                        .await
                        .map_err(api)?;
                    started(outcome)
                }
            }
        }
        DevopsCommand::Runs { item } => {
            let item = live_item(client, &item).await?;
            let runs = client.list_job_instances(&item.key).await.map_err(api)?;
            Ok(show(&report::job_runs(&runs.items), ctx.format))
        }
        DevopsCommand::Cancel {
            item,
            run_id,
            confirm: c,
        } => {
            let item = live_item(client, &item).await?;
            let runs = client.list_job_instances(&item.key).await.map_err(api)?;
            let run = runs
                .items
                .iter()
                .find(|r| r.id.eq_ignore_ascii_case(&run_id))
                .ok_or_else(|| format!("{} has no recent run {run_id}", item.display_name))?;
            let plan = plan_cancel(run, &item.display_name);
            let effects = format!("This stops run {} of {}.", run.id, item.display_name);
            match confirm(plan, &effects, c.yes, None, false) {
                Err(text) => not_sent(text, c.yes, false),
                Ok(write) => client
                    .cancel_job(write)
                    .await
                    .map(|()| "Fabric was asked to stop the run.".to_string())
                    .map_err(|e| send_error(SendError::Api(e))),
            }
        }
        DevopsCommand::SparkSessions { workspace } => {
            let ws = client.find_workspace(&workspace).await?;
            let sessions = client.list_livy_sessions(&ws.id).await.map_err(api)?;
            Ok(show(
                &report::livy_sessions(&sessions.items, sessions.complete),
                ctx.format,
            ))
        }
        DevopsCommand::Schedules { item } => {
            let item = live_item(client, &item).await?;
            let all = client
                .list_stored_schedules(&item.key, job_type(&item)?)
                .await
                .map_err(api)?;
            Ok(show(
                &report::schedules(&all.items, all.complete),
                ctx.format,
            ))
        }
        DevopsCommand::ScheduleCreate {
            item,
            schedule,
            confirm: c,
        } => {
            let draft = draft(&schedule, None)?;
            let item = live_item(client, &item).await?;
            let job_type = job_type(&item)?;
            let existing = client
                .list_stored_schedules(&item.key, job_type)
                .await
                .map_err(api)?
                .items
                .len();
            let plan = plan_create(&item.key, &item.display_name, job_type, existing, &draft)
                .map_err(schedule_problem)?;
            let first = format!("This adds a schedule to {}.", item.display_name);
            let effects = schedule_effects(&first, &draft, None, ctx.now);
            match confirm(plan, &effects, c.yes, None, false) {
                Err(text) => not_sent(text, c.yes, false),
                Ok(write) => client
                    .send_new_schedule(write, &item.key, job_type, existing)
                    .await
                    .map(|()| "Schedule added.".to_string())
                    .map_err(send_error),
            }
        }
        DevopsCommand::ScheduleUpdate {
            item,
            schedule_id,
            schedule,
            confirm: c,
        } => {
            let (item, stored) = live_schedule(client, &item, &schedule_id).await?;
            let draft = draft(&schedule, Some(&stored.parsed))?;
            let plan = plan_schedule_update(&stored, &item.display_name, &draft)
                .map_err(schedule_problem)?;
            let first = format!("This replaces schedule {schedule_id}.");
            let effects = schedule_effects(&first, &draft, Some(&stored), ctx.now);
            change_schedule(client, plan, &stored, &effects, &c).await
        }
        DevopsCommand::ScheduleEnable {
            item,
            schedule_id,
            confirm: c,
        } => {
            let (item, stored) = live_schedule(client, &item, &schedule_id).await?;
            let plan = plan_set_enabled(&stored, &item.display_name, true);
            let effects = toggle_effects(&stored, true, ctx.now);
            change_schedule(client, plan, &stored, &effects, &c).await
        }
        DevopsCommand::ScheduleDisable {
            item,
            schedule_id,
            confirm: c,
        } => {
            let (item, stored) = live_schedule(client, &item, &schedule_id).await?;
            let plan = plan_set_enabled(&stored, &item.display_name, false);
            let effects = toggle_effects(&stored, false, ctx.now);
            change_schedule(client, plan, &stored, &effects, &c).await
        }
        DevopsCommand::ScheduleDelete {
            item,
            schedule_id,
            confirm: c,
        } => {
            let (item, stored) = live_schedule(client, &item, &schedule_id).await?;
            let plan = plan_delete(&stored, &item.display_name);
            change_schedule(client, plan, &stored, &delete_effects(&stored), &c).await
        }
    }
}

async fn change_schedule(
    client: &Client<'_>,
    plan: WritePlan,
    stored: &StoredSchedule,
    effects: &str,
    c: &ConfirmHigh,
) -> Result<String, String> {
    match confirm(plan, effects, c.yes, c.confirm_name.as_deref(), false) {
        Err(text) => not_sent(text, c.yes, false),
        Ok(write) => client
            .send_schedule_change(write, stored)
            .await
            .map(|()| "Done.".to_string())
            .map_err(send_error),
    }
}

fn commit(
    ws: &Workspace,
    status: &SyncStatus,
    items: &[String],
    files: &[String],
    all: bool,
    comment: &str,
) -> Result<(WritePlan, String), String> {
    let picked = selection(status, items, files, all)?;
    let plan =
        plan_commit(&ws.id, &ws.display_name, status, &picked, comment).map_err(git_refusal)?;
    Ok((plan, commit_effects(status, &picked)))
}

fn update(
    ws: &Workspace,
    status: &SyncStatus,
    prefer: Option<Prefer>,
) -> Result<(WritePlan, String), String> {
    let policy = prefer.map(|p| match p {
        Prefer::Git => ConflictPolicy::PreferGit,
        Prefer::Workspace => ConflictPolicy::PreferWorkspace,
    });
    let plan = plan_update(&ws.id, &ws.display_name, status, policy).map_err(git_refusal)?;
    Ok((plan, update_text(status, policy)))
}

fn start(item: &Item, params: &[String]) -> Result<(WritePlan, &'static str), String> {
    let job_type = runnable_job_type(&item.item_type)
        .ok_or_else(|| format!("SQLLY cannot start a {}", item.item_type.api_name()))?;
    // One flag is one parameter, whatever its value holds.
    if let Some(bad) = params.iter().find(|p| p.contains(['\n', '\r'])) {
        return Err(format!("the parameter \"{bad}\" has a line break"));
    }
    let params = parse_parameters(&params.join("\n"))
        .map_err(|line| format!("\"{line}\" is not name=value, or the name is used twice"))?;
    Ok((
        plan_start(&item.key, &item.display_name, job_type, &params),
        job_type,
    ))
}

fn start_effects(item: &Item, params: &[String]) -> String {
    let mut out = format!("This starts {} once.\n", item.display_name);
    for p in params {
        out.push_str(&format!("  {p}\n"));
    }
    out
}

fn started(outcome: StartOutcome) -> Result<String, String> {
    match outcome {
        StartOutcome::Accepted { run_id: Some(id) } => Ok(format!("Started run {id}.")),
        StartOutcome::Accepted { run_id: None } => {
            Ok("Fabric accepted the run and has not listed it yet.".into())
        }
        StartOutcome::FoundAfterLostAnswer { run } => Ok(format!(
            "Fabric's answer was lost, but a new run appeared: {}. Someone else may have started it.",
            run.id
        )),
        StartOutcome::Unknown { error } => Err(format!(
            "Fabric's answer was lost and no new run is listed yet ({error}). It may still start: look at `runs` before you try again."
        )),
    }
}

// ---- sample tenant ------------------------------------------------------------

fn run_sample(command: DevopsCommand, ctx: &CmdContext) -> Result<String, String> {
    let tenant = sample_tenant(ctx.now);
    let inv = &tenant.inventory;
    let workspace = |wanted: &str| {
        pick("workspace", &inv.workspaces, wanted, |w| {
            (w.id.as_str(), w.display_name.as_str())
        })
    };
    let item = |args: &ItemArgs| -> Result<Item, String> {
        let ws = workspace(&args.workspace)?;
        let items: Vec<Item> = inv.items_in(&ws.id).cloned().collect();
        pick("item", &items, &args.item, |i| {
            (i.key.item_id.as_str(), i.display_name.as_str())
        })
        .cloned()
    };
    let review = |args: &DeployArgs| -> Result<DeployReview, String> {
        let pipelines = &tenant.deployment.inventory.pipelines;
        let found = pick("deployment pipeline", pipelines, &args.pipeline, |p| {
            (p.pipeline.id.as_str(), p.pipeline.display_name.as_str())
        })?;
        let stages = found.stages.as_ref().map_err(|e| e.to_string())?;
        let (source, target) = stage_pair(stages, args.from.as_deref())?;
        let items = |stage: &str| {
            tenant
                .deployment
                .details
                .iter()
                .filter(|d| d.pipeline_id == found.pipeline.id)
                .flat_map(|d| &d.stage_items)
                .find(|i| i.stage_id == stage)
                .and_then(|i| i.items.as_ref().ok())
                .map(|l| l.items.clone())
                .unwrap_or_default()
        };
        let source_items = items(&source.id);
        let ids = deploy_ids(&source_items, args)?;
        Ok(sample::deploy_review(
            &found.pipeline.id,
            &source,
            &target,
            &source_items,
            &items(&target.id),
            &ids,
        ))
    };
    let schedules = |item: &Item| -> Vec<StoredSchedule> {
        sample::schedules(ctx.now)
            .into_iter()
            .filter(|s| s.parsed.item == item.key)
            .collect()
    };
    let dry = |plan: WritePlan, effects: &str| match confirm(plan, effects, true, None, true) {
        Err(text) => Ok(text),
        Ok(_) => Err("the sample tenant cannot be changed".to_string()),
    };
    match command {
        DevopsCommand::GitStatus { workspace: ws } => {
            let status = sample::sync_status(&workspace(&ws)?.id);
            Ok(show(&report::git_status(&status), ctx.format))
        }
        DevopsCommand::Commit {
            workspace: ws,
            items,
            files,
            all,
            comment,
            ..
        } => {
            let ws = workspace(&ws)?;
            let status = sample::sync_status(&ws.id);
            let (plan, effects) = commit(ws, &status, &items, &files, all, &comment)?;
            dry(plan, &effects)
        }
        DevopsCommand::Update {
            workspace: ws,
            prefer,
            ..
        } => {
            let ws = workspace(&ws)?;
            let (plan, effects) = update(ws, &sample::sync_status(&ws.id), prefer)?;
            dry(plan, &effects)
        }
        DevopsCommand::DeployCheck { deploy } => {
            Ok(show(&report::deploy_review(&review(&deploy)?), ctx.format))
        }
        DevopsCommand::Deploy { deploy, note, .. } => {
            let review = review(&deploy)?;
            let plan = plan_deploy(&review, &note).map_err(deploy_refusal)?;
            dry(plan, &report::deploy_review(&review).to_markdown())
        }
        DevopsCommand::ModelSources { workspace: ws } => {
            let ws = workspace(&ws)?;
            let findings: Vec<_> = sample::model_sources(&tenant)
                .into_iter()
                .filter(|f| f.model.workspace_id == ws.id)
                .collect();
            Ok(show(
                &report::model_sources(&findings, &Coverage::default()),
                ctx.format,
            ))
        }
        DevopsCommand::Variables { workspaces } => {
            let found = workspaces
                .iter()
                .map(|w| workspace(w).map(|w| (w.id.clone(), w.display_name.clone())))
                .collect::<Result<Vec<_>, _>>()?;
            let ids: Vec<String> = found.iter().map(|(id, _)| id.clone()).collect();
            let rows = variables::variable_rows(
                &ids,
                &sample::variable_libraries(),
                &sample::variable_uses(),
            );
            Ok(show(
                &report::variables(&found, &rows, &Coverage::default()),
                ctx.format,
            ))
        }
        DevopsCommand::Run {
            item: args, params, ..
        } => {
            let item = item(&args)?;
            let (plan, _) = start(&item, &params)?;
            dry(plan, &start_effects(&item, &params))
        }
        DevopsCommand::Runs { item: args } => {
            let item = item(&args)?;
            let runs: Vec<_> = tenant
                .jobs
                .iter()
                .filter(|r| r.item == item.key)
                .cloned()
                .collect();
            Ok(show(&report::job_runs(&runs), ctx.format))
        }
        DevopsCommand::Cancel {
            item: args, run_id, ..
        } => {
            let item = item(&args)?;
            let run = tenant
                .jobs
                .iter()
                .find(|r| r.item == item.key && r.id == run_id)
                .ok_or_else(|| format!("{} has no recent run {run_id}", item.display_name))?;
            dry(
                plan_cancel(run, &item.display_name),
                &format!("This stops run {} of {}.", run.id, item.display_name),
            )
        }
        DevopsCommand::SparkSessions { workspace: ws } => {
            let ws = workspace(&ws)?;
            let sessions: Vec<_> = sample::livy_sessions(ctx.now)
                .into_iter()
                .filter(|l| l.item.as_ref().is_none_or(|k| k.workspace_id == ws.id))
                .collect();
            Ok(show(&report::livy_sessions(&sessions, true), ctx.format))
        }
        DevopsCommand::Schedules { item: args } => Ok(show(
            &report::schedules(&schedules(&item(&args)?), true),
            ctx.format,
        )),
        DevopsCommand::ScheduleCreate {
            item: args,
            schedule,
            ..
        } => {
            let item = item(&args)?;
            let draft = draft(&schedule, None)?;
            let plan = plan_create(
                &item.key,
                &item.display_name,
                job_type(&item)?,
                schedules(&item).len(),
                &draft,
            )
            .map_err(schedule_problem)?;
            dry(
                plan,
                &schedule_effects("This adds a schedule.", &draft, None, ctx.now),
            )
        }
        DevopsCommand::ScheduleUpdate {
            item: args,
            schedule_id,
            schedule,
            ..
        } => {
            let item = item(&args)?;
            let stored = find_schedule(&schedules(&item), &schedule_id)?;
            let draft = draft(&schedule, Some(&stored.parsed))?;
            let plan = plan_schedule_update(&stored, &item.display_name, &draft)
                .map_err(schedule_problem)?;
            let first = format!("This replaces schedule {schedule_id}.");
            dry(
                plan,
                &schedule_effects(&first, &draft, Some(&stored), ctx.now),
            )
        }
        DevopsCommand::ScheduleEnable {
            item: args,
            schedule_id,
            ..
        } => {
            let item = item(&args)?;
            let stored = find_schedule(&schedules(&item), &schedule_id)?;
            dry(
                plan_set_enabled(&stored, &item.display_name, true),
                &toggle_effects(&stored, true, ctx.now),
            )
        }
        DevopsCommand::ScheduleDisable {
            item: args,
            schedule_id,
            ..
        } => {
            let item = item(&args)?;
            let stored = find_schedule(&schedules(&item), &schedule_id)?;
            dry(
                plan_set_enabled(&stored, &item.display_name, false),
                &toggle_effects(&stored, false, ctx.now),
            )
        }
        DevopsCommand::ScheduleDelete {
            item: args,
            schedule_id,
            ..
        } => {
            let item = item(&args)?;
            let stored = find_schedule(&schedules(&item), &schedule_id)?;
            dry(
                plan_delete(&stored, &item.display_name),
                &delete_effects(&stored),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        args: DevopsArgs,
    }

    fn sample(words: &[&str]) -> Result<String, String> {
        let cli = Cli::try_parse_from(std::iter::once("devops").chain(words.iter().copied()))
            .map_err(|e| e.to_string())?;
        let ctx = CmdContext {
            sample: true,
            token: None,
            onelake_token: None,
            format: OutputFormat::Json,
            now: chrono::Utc::now(),
        };
        run_sample(cli.args.command, &ctx)
    }

    fn dev() -> String {
        let tenant = sample_tenant(chrono::Utc::now());
        tenant
            .inventory
            .workspaces
            .iter()
            .find(|w| !sample::sync_status(&w.id).changes.is_empty())
            .unwrap()
            .id
            .clone()
    }

    #[test]
    fn nothing_is_sent_without_yes_and_the_name() {
        let status = sample::sync_status(&dev());
        let ws = Workspace {
            id: dev(),
            display_name: "Sales Dev".into(),
            description: None,
            capacity_id: None,
            environment: None,
        };
        let plan = || update(&ws, &status, Some(Prefer::Git)).unwrap().0;
        assert!(confirm(plan(), "", false, Some("Sales Dev"), false).is_err());
        assert!(confirm(plan(), "", true, None, false).is_err());
        assert!(confirm(plan(), "", true, Some("Sales"), false).is_err());
        assert!(confirm(plan(), "", true, Some("Sales Dev"), false).is_ok());
        assert!(confirm(plan(), "", true, Some("Sales Dev"), true).is_err());
    }

    #[test]
    fn a_dry_run_succeeds_and_a_refused_yes_fails() {
        assert!(not_sent("x".into(), false, false).is_ok());
        assert!(not_sent("x".into(), true, false).is_err());
        assert!(not_sent("x".into(), true, true).is_ok());
    }

    #[test]
    fn the_sample_tenant_answers_the_reads() {
        let dev = dev();
        for words in [
            vec!["git-status", "--workspace", dev.as_str()],
            vec!["model-sources", "--workspace", dev.as_str()],
            vec!["variables", "--workspace", dev.as_str()],
            vec!["spark-sessions", "--workspace", dev.as_str()],
        ] {
            let text = sample(&words).unwrap();
            assert!(text.contains("\"rows\""), "{words:?}");
        }
        assert!(sample(&["commit", "--workspace", &dev]).is_err());
    }

    #[test]
    fn a_wrong_name_stops_a_change_that_needs_none() {
        let key = sqlly_fabric::ResourceKey {
            workspace_id: "ws".into(),
            item_id: "it".into(),
        };
        let plan = || plan_start(&key, "Load", "Pipeline", &[]);
        assert!(!plan().needs_typed_target());
        assert!(confirm(plan(), "", true, None, false).is_ok());
        assert!(confirm(plan(), "", true, Some("Other"), false).is_err());
    }

    fn schedule_args(words: &[&str]) -> ScheduleArgs {
        #[derive(Parser)]
        struct One {
            #[command(flatten)]
            schedule: ScheduleArgs,
        }
        let base = [
            "x",
            "--every",
            "daily",
            "--times",
            "06:00",
            "--start",
            "2020-01-01T00:00",
            "--end",
            "2099-01-01T00:00",
        ];
        One::try_parse_from(base.iter().chain(words))
            .unwrap()
            .schedule
    }

    #[test]
    fn a_schedule_update_keeps_the_zone_and_a_schedule_that_is_off() {
        let mut stored = sample::schedules(chrono::Utc::now()).remove(0).parsed;
        stored.enabled = false;
        stored.time_zone = Some("Central Standard Time".into());
        let kept = draft(&schedule_args(&[]), Some(&stored)).unwrap();
        assert!(!kept.enabled);
        assert_eq!(kept.time_zone, "Central Standard Time");
        let moved = draft(&schedule_args(&["--time-zone", "UTC"]), Some(&stored)).unwrap();
        assert_eq!(moved.time_zone, "UTC");
        let new = draft(&schedule_args(&[]), None).unwrap();
        assert!(new.enabled);
        assert_eq!(new.time_zone, "UTC");
    }

    #[test]
    fn a_schedule_plan_says_what_is_saved_and_that_a_past_start_runs_now() {
        let mut new = draft(&schedule_args(&[]), None).unwrap();
        let text = |d: &ScheduleDraft| schedule_effects("Adds.", d, None, chrono::Utc::now());
        assert!(text(&new).contains("06:00") && text(&new).contains("2020-01-01T00:00"));
        assert!(text(&new).contains("may run the job at once"));
        new.enabled = false;
        assert!(!text(&new).contains("may run the job at once"));
    }

    #[test]
    fn a_plan_says_when_schedule_parameters_could_be_lost() {
        let key = sqlly_fabric::ResourceKey {
            workspace_id: "ws".into(),
            item_id: "it".into(),
        };
        let stored = |extra: &str| {
            let body = format!(
                r#"{{"value":[{{"id":"s1","enabled":true,"configuration":{{"type":"Cron","interval":5}}{extra}}}]}}"#
            );
            sqlly_fabric::devops::schedule_edit::parse_stored_page(&body, &key, "Pipeline")
                .unwrap()
                .items
                .remove(0)
        };
        let off = |s: &StoredSchedule| toggle_effects(s, false, chrono::Utc::now());
        assert!(off(&stored("")).contains("this change loses them"));
        assert!(!off(&stored(r#","executionData":{"a":1}"#)).contains("loses them"));
    }

    #[test]
    fn a_plan_names_deletions_and_the_side_that_wins() {
        let change = |name: &str, workspace, remote| sqlly_fabric::devops::git::ItemChange {
            object_id: None,
            logical_id: Some(name.into()),
            name: name.into(),
            item_type: ItemType::Notebook,
            workspace,
            remote,
            conflict: sqlly_fabric::devops::git::Conflict::None,
            files: Vec::new(),
        };
        let status = SyncStatus {
            changes: vec![
                change("Old", Some(ChangeKind::Deleted), None),
                change(
                    "Both",
                    Some(ChangeKind::Modified),
                    Some(ChangeKind::Modified),
                ),
            ],
            ..Default::default()
        };
        let all = selection(&status, &[], &[], true).unwrap();
        assert!(commit_effects(&status, &all).contains("Old (deletes it from Git)"));
        assert!(update_text(&status, Some(ConflictPolicy::PreferGit)).contains("Git wins"));
        assert!(
            update_text(&status, Some(ConflictPolicy::PreferWorkspace))
                .contains("The workspace wins")
        );
    }

    #[test]
    fn one_flag_is_one_parameter() {
        let tenant = sample_tenant(chrono::Utc::now());
        let item = tenant
            .inventory
            .items
            .iter()
            .find(|i| i.item_type == ItemType::DataPipeline)
            .unwrap();
        assert!(start(item, &["a=1".into()]).is_ok());
        assert!(start(item, &["a=1\nb=2".into()]).is_err());
    }

    #[test]
    fn files_need_one_item() {
        let status = sample::sync_status(&dev());
        let files = ["notebook-content.py".to_string()];
        let one = ["SilverTransform".to_string()];
        assert!(selection(&status, &one, &files, false).is_ok());
        assert!(selection(&status, &[], &files, false).is_err());
    }
}
