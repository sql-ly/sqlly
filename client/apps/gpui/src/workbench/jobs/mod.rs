//! Named jobs: what runs, when, what it did last, and whom it tells. Every
//! action goes through `sqlly-cli jobs`, the same way the scheduler starts a
//! job, so the app and an unattended run follow the same rules.

use chrono::{DateTime, Local, Utc};
use gpui::prelude::*;
use gpui::{AnyView, App, Context, Entity, Global, Subscription, Window};
use gpui_component::IndexPath;
use gpui_component::input::{InputState, TextareaState};
use gpui_component::select::SelectState;
use serde_json::Value;
use sqlly_core::{CellValue, ResultColumn};
use sqlly_datatable::SqllyDataTable;
use sqlly_services::tool_read::{ReadError, ToolTable};

mod form;
mod view;

use super::kit::{self, CancelOnDrop, Load};
use super::{Surface, WorkbenchContext};
use crate::localization::{format, select_labels, text};
use form::Form;

type Choice = SelectState<Vec<String>>;

/// The work the form offers, in the order of its picker. Other commands are
/// added with the CLI or in the file.
const WORK: [&str; 6] = ["read", "csv", "excel", "parquet", "script", "dump"];
/// Kinds of channel, in the order of their picker.
const KINDS: [&str; 4] = ["slack", "teams", "webhook", "email"];

/// A command another tool wants to have scheduled, on its way to the form.
struct Handed {
    name: String,
    command: Vec<String>,
}

impl Global for Handed {}

/// Open the Jobs tab with its form filled in: a job called `name` that runs
/// `sqlly-cli` with the words of `command`. Nothing is saved or run until the
/// user presses Save.
pub(crate) fn open_with_command(
    ctx: &WorkbenchContext,
    name: &str,
    command: Vec<String>,
    cx: &mut App,
) {
    cx.set_global(Handed {
        name: name.to_string(),
        command,
    });
    ctx.open_surface(Surface::Jobs, cx);
}

/// `text` as a job's name: lower-case letters, digits and single dashes.
fn job_name(text: &str) -> String {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        .to_ascii_lowercase()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Panel {
    Job,
    AddJob,
    Channels,
}

/// An action that waits for the user's yes.
struct Pending {
    question: String,
    /// What will run, as it is written.
    work: Option<String>,
    args: Vec<String>,
}

struct Notice {
    text: String,
    failed: bool,
}

struct Jobs {
    list: Load<Value>,
    history: Load<Value>,
    history_grid: Option<Entity<SqllyDataTable>>,
    /// File and name.
    selected: Option<(String, String)>,
    panel: Panel,
    pending: Option<Pending>,
    notice: Option<Notice>,
    busy: bool,
    connections: Vec<String>,
    connection: Entity<Choice>,
    work: Entity<Choice>,
    name: Entity<InputState>,
    database: Entity<InputState>,
    source: Entity<TextareaState>,
    /// Takes the place of the work picked in the form.
    command: Vec<String>,
    output: Entity<InputState>,
    when: Entity<InputState>,
    cron: Entity<InputState>,
    send_to: Vec<String>,
    kind: Entity<Choice>,
    channel_name: Entity<InputState>,
    recipients: Entity<InputState>,
    secret: Entity<InputState>,
    _list: Option<CancelOnDrop>,
    _history: Option<CancelOnDrop>,
    _action: Option<CancelOnDrop>,
    _handed: Subscription,
}

pub fn build(ctx: WorkbenchContext, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| {
        let mut this = Jobs::new(ctx, window, cx);
        this.take_handed(window, cx);
        this.reload(cx);
        this
    })
    .into()
}

/// Run `sqlly-cli jobs` and give back its answer. A job that failed is an
/// answer too: only a command that said nothing usable is an error.
#[cfg(not(target_arch = "wasm32"))]
async fn ask(args: Vec<String>, input: Option<String>) -> Result<Value, ReadError> {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt as _;

    let failed = |e: std::io::Error| ReadError::Failed(e.to_string());
    let mut command = tokio::process::Command::new(crate::cli_command::cli_path());
    // Not ended with the tab: half a job is worse than a finished one.
    command
        .args(["--json", "jobs"])
        .args(args)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    let mut child = command.spawn().map_err(failed)?;
    if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
        stdin.write_all(input.as_bytes()).await.map_err(failed)?;
    }
    let output = child.wait_with_output().await.map_err(failed)?;
    let answer = serde_json::from_slice::<Value>(&output.stdout).ok();
    match answer {
        Some(answer) if answer["ok"] == true || !answer["data"].is_null() => Ok(answer),
        Some(answer) => Err(ReadError::Failed(message(&answer))),
        None => Err(ReadError::Failed(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        )),
    }
}

#[cfg(target_arch = "wasm32")]
async fn ask(_: Vec<String>, _: Option<String>) -> Result<Value, ReadError> {
    Err(ReadError::Failed(text("workbench.jobs.desktop_only")))
}

fn message(answer: &Value) -> String {
    let error = &answer["error"];
    let mut out = error["message"].as_str().unwrap_or_default().to_string();
    if let Some(hint) = error["hint"].as_str() {
        out.push('\n');
        out.push_str(hint);
    }
    out
}

fn words(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| (*a).to_string()).collect()
}

fn local_time(value: &Value) -> Option<String> {
    let at: DateTime<Utc> = value.as_str()?.parse().ok()?;
    Some(
        at.with_timezone(&Local)
            .format("%Y-%m-%d %H:%M")
            .to_string(),
    )
}

fn outcome(word: &str) -> String {
    match word {
        "done" => text("workbench.jobs.outcome.done"),
        "condition_true" => text("workbench.jobs.outcome.condition_true"),
        "condition_false" => text("workbench.jobs.outcome.condition_false"),
        "baseline" => text("workbench.jobs.outcome.baseline"),
        "unknown" => text("workbench.jobs.outcome.unknown"),
        "failed" => text("workbench.jobs.outcome.failed"),
        "refused" => text("workbench.jobs.outcome.refused"),
        "cancelled" => text("workbench.jobs.outcome.cancelled"),
        "interrupted" => text("workbench.jobs.outcome.interrupted"),
        "skipped_overlap" => text("workbench.jobs.outcome.skipped_overlap"),
        "skipped_missed" => text("workbench.jobs.outcome.skipped_missed"),
        "skipped_paused" => text("workbench.jobs.outcome.skipped_paused"),
        other => other.to_string(),
    }
}

fn is_bad(word: &str) -> bool {
    matches!(word, "unknown" | "failed" | "refused" | "interrupted")
}

fn delivery(word: &str) -> String {
    match word {
        "sent" => text("workbench.jobs.delivery.sent"),
        "unknown" => text("workbench.jobs.delivery.unknown"),
        _ => text("workbench.jobs.delivery.not_sent"),
    }
}

/// The past runs as a table: when, result, rows, messages, details.
fn history_table(runs: &[Value]) -> ToolTable {
    let column = |name: String| ResultColumn {
        name,
        data_type: "text".into(),
        nullable: true,
    };
    let cell = |text: Option<String>| text.map_or(CellValue::Null, CellValue::String);
    ToolTable {
        columns: vec![
            column(text("workbench.jobs.column.started")),
            column(text("workbench.jobs.column.result")),
            column(text("workbench.jobs.column.rows")),
            column(text("workbench.jobs.column.messages")),
            column(text("workbench.jobs.column.details")),
        ],
        rows: runs
            .iter()
            .map(|run| {
                let sent: Vec<String> = run["deliveries"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|sent| {
                        std::format!(
                            "{}: {}",
                            sent["channel"].as_str().unwrap_or_default(),
                            delivery(sent["result"].as_str().unwrap_or_default())
                        )
                    })
                    .collect();
                vec![
                    cell(local_time(&run["started"])),
                    cell(run["outcome"].as_str().map(outcome)),
                    run["rows"].as_i64().map_or(CellValue::Null, CellValue::I64),
                    cell((!sent.is_empty()).then(|| sent.join(", "))),
                    cell(run["detail"].as_str().map(str::to_string)),
                ]
            })
            .collect(),
        truncated: false,
    }
}

fn array<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value[key].as_array().map_or(&[], Vec::as_slice)
}

impl Jobs {
    fn new(ctx: WorkbenchContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut connections: Vec<String> = ctx.connections().into_iter().map(|p| p.name).collect();
        connections.sort_by_key(|name| name.to_lowercase());
        let current = ctx
            .profile
            .as_ref()
            .and_then(|profile| connections.iter().position(|name| *name == profile.name))
            .map(IndexPath::new);
        let input = |placeholder: &'static str, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| InputState::new(window, cx).placeholder(placeholder))
        };
        let names = connections.clone();
        let work = || {
            vec![
                text("workbench.jobs.work.read"),
                text("workbench.jobs.work.csv"),
                text("workbench.jobs.work.excel"),
                text("workbench.jobs.work.parquet"),
                text("workbench.jobs.work.script"),
                text("workbench.jobs.work.dump"),
            ]
        };
        let kinds = || {
            vec![
                "Slack".to_string(),
                "Microsoft Teams".to_string(),
                "Webhook".to_string(),
                text("workbench.jobs.kind_email"),
            ]
        };
        let first = Some(IndexPath::new(0));
        Self {
            list: Load::Idle,
            history: Load::Idle,
            history_grid: None,
            selected: None,
            panel: Panel::Job,
            pending: None,
            notice: None,
            busy: false,
            connections,
            connection: cx.new(|cx| SelectState::new(names, current, window, cx)),
            work: cx.new(|cx| SelectState::new(select_labels(window, cx, work), first, window, cx)),
            name: input("late-orders", window, cx),
            database: input("", window, cx),
            source: cx.new(|cx| TextareaState::new(window, cx).auto_grow(3, 12)),
            command: Vec::new(),
            output: input("exports/{job}-{date}-{time}.csv", window, cx),
            when: input("rows > 0", window, cx),
            cron: input("0 7 * * 1-5", window, cx),
            send_to: Vec::new(),
            kind: cx
                .new(|cx| SelectState::new(select_labels(window, cx, kinds), first, window, cx)),
            channel_name: input("ops", window, cx),
            recipients: input("ops@example.com", window, cx),
            secret: cx.new(|cx| InputState::new(window, cx).masked(true)),
            _list: None,
            _history: None,
            _action: None,
            // The tab may be open already when another tool hands something over.
            _handed: cx.observe_global_in::<Handed>(window, Self::take_handed),
        }
    }

    fn take_handed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !cx.has_global::<Handed>() {
            return;
        }
        let Handed { name, command } = cx.remove_global::<Handed>();
        self.name.update(cx, |input, cx| {
            input.set_value(job_name(&name), window, cx);
        });
        self.command = command;
        self.panel = Panel::AddJob;
        self.pending = None;
        self.notice = None;
        cx.notify();
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        self.list = Load::Loading;
        self._list = Some(kit::run_task(
            cx,
            |_| ask(words(&["list"]), None),
            |this, result, cx| match result {
                Ok(answer) => {
                    let keep = this
                        .selected
                        .take()
                        .filter(|wanted| find(&answer["data"], wanted).is_some());
                    this.selected =
                        keep.or_else(|| array(&answer["data"], "jobs").first().and_then(key_of));
                    this.list = Load::Ready(answer["data"].clone());
                    this.load_history(cx);
                }
                Err(e) => this.list = Load::Error(e),
            },
        ));
        cx.notify();
    }

    fn load_history(&mut self, cx: &mut Context<Self>) {
        self.history_grid = None;
        let Some((file, name)) = self.selected.clone() else {
            self.history = Load::Idle;
            self._history = None;
            return;
        };
        self.history = Load::Loading;
        let args = vec![
            "history".into(),
            name,
            std::format!("--file={file}"),
            "--limit=200".into(),
        ];
        self._history = Some(kit::run_task(
            cx,
            |_| ask(args, None),
            |this, result, cx| match result {
                Ok(answer) => {
                    let runs = answer["data"]["runs"].clone();
                    let rows = runs.as_array().map_or(&[][..], Vec::as_slice);
                    if !rows.is_empty() {
                        this.history_grid = kit::grid(&history_table(rows), cx);
                    }
                    this.history = Load::Ready(runs);
                }
                Err(e) => this.history = Load::Error(e),
            },
        ));
        cx.notify();
    }

    fn select(&mut self, key: (String, String), cx: &mut Context<Self>) {
        self.panel = Panel::Job;
        self.pending = None;
        self.notice = None;
        if self.selected.as_ref() != Some(&key) {
            self.selected = Some(key);
            self.load_history(cx);
        }
        cx.notify();
    }

    /// Do something that changes jobs, then read them again.
    fn act(&mut self, args: Vec<String>, input: Option<String>, cx: &mut Context<Self>) {
        self.busy = true;
        self.pending = None;
        self.notice = None;
        let running = crate::quit_question::begin_job("workbench.jobs.tab_title", cx);
        self._action = Some(kit::run_task(
            cx,
            |_| async move {
                let _running = running;
                ask(args, input).await
            },
            |this, result, cx| {
                this.busy = false;
                this.notice = Some(match result {
                    Ok(answer) => notice(&answer),
                    Err(e) => Notice {
                        text: match e {
                            ReadError::Failed(why) => why,
                            other => other.to_string(),
                        },
                        failed: true,
                    },
                });
                this.reload(cx);
            },
        ));
        cx.notify();
    }

    /// `jobs <action> <name>` for the selected job.
    fn job_args(&self, action: &str) -> Vec<String> {
        let Some((file, name)) = &self.selected else {
            return Vec::new();
        };
        vec![action.into(), name.clone(), std::format!("--file={file}")]
    }

    fn job(&self) -> Option<&Value> {
        find(self.list.ready()?, self.selected.as_ref()?)
    }

    /// Ask first when the job changes data, naming where.
    fn act_or_ask(&mut self, action: &str, cx: &mut Context<Self>) {
        let mut args = self.job_args(action);
        let Some(job) = self.job() else {
            return;
        };
        if job["changes_data"] != true {
            return self.act(args, None, cx);
        }
        let at = [("target", target(job))];
        let question = if action == "schedule" {
            // `run` has no --yes: the consent in the file is its yes.
            args.push("--yes".into());
            format("workbench.jobs.ask_schedule", &at)
        } else {
            format("workbench.jobs.ask_run", &at)
        };
        self.pending = Some(Pending {
            question,
            work: Some(work_text(job)),
            args,
        });
        cx.notify();
    }

    fn ask_remove(&mut self, cx: &mut Context<Self>) {
        let mut args = self.job_args("remove");
        args.push("--yes".into());
        let Some((file, name)) = self.selected.clone() else {
            return;
        };
        self.pending = Some(Pending {
            question: format(
                "workbench.jobs.ask_remove",
                &[("job", name), ("file", file)],
            ),
            work: None,
            args,
        });
        cx.notify();
    }

    /// Show the work as it is now; the yes covers exactly that.
    fn ask_allow(&mut self, cx: &mut Context<Self>) {
        let args = self.job_args("allow-changes");
        let Some(job) = self.job() else {
            return;
        };
        let question = format("workbench.jobs.ask_allow", &[("target", target(job))]);
        self.busy = true;
        self.notice = None;
        let mut confirmed = args.clone();
        confirmed.push("--yes".into());
        self._action = Some(kit::run_task(
            cx,
            |_| ask(args, None),
            |this, result, _| {
                this.busy = false;
                match result {
                    Ok(answer) => {
                        let shown = answer["data"]["sha256"].as_str().unwrap_or_default();
                        confirmed.extend(["--expect".into(), shown.to_string()]);
                        this.pending = Some(Pending {
                            question,
                            work: answer["data"]["work"].as_str().map(str::to_string),
                            args: confirmed,
                        });
                    }
                    Err(e) => {
                        this.notice = Some(Notice {
                            text: e.to_string(),
                            failed: true,
                        });
                    }
                }
            },
        ));
        cx.notify();
    }

    fn save_job(&mut self, cx: &mut Context<Self>) {
        let row = |choice: &Entity<Choice>| choice.read(cx).selected_index(cx).map(|ix| ix.row);
        let value = |input: &Entity<InputState>| input.read(cx).value().trim().to_string();
        let connection = row(&self.connection).and_then(|row| self.connections.get(row).cloned());
        let form = Form {
            name: value(&self.name),
            connection: connection.unwrap_or_default(),
            database: value(&self.database),
            work: row(&self.work)
                .and_then(|row| WORK.get(row).copied())
                .unwrap_or("read"),
            source: self.source.read(cx).value().trim().to_string(),
            command: self.command.clone(),
            output: value(&self.output),
            when: value(&self.when),
            cron: value(&self.cron),
            send_to: self.send_to.clone(),
        };
        let exists = self.list.ready().is_some_and(|list| {
            array(list, "jobs")
                .iter()
                .any(|job| job["name"] == form.name)
        });
        if exists {
            self.notice = Some(Notice {
                text: format("workbench.jobs.name_taken", &[("job", form.name)]),
                failed: true,
            });
            return cx.notify();
        }
        match form.args() {
            Some(args) => {
                self.panel = Panel::Job;
                self.command = Vec::new();
                self.act(args, None, cx);
            }
            None => {
                self.notice = Some(Notice {
                    text: text("workbench.jobs.form_incomplete"),
                    failed: true,
                });
                cx.notify();
            }
        }
    }

    fn save_channel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let kind = self
            .kind
            .read(cx)
            .selected_index(cx)
            .and_then(|ix| KINDS.get(ix.row).copied())
            .unwrap_or("slack");
        let name = self.channel_name.read(cx).value().trim().to_string();
        let secret = self.secret.read(cx).value().trim().to_string();
        if name.is_empty() || secret.is_empty() {
            self.notice = Some(Notice {
                text: text("workbench.jobs.channel_incomplete"),
                failed: true,
            });
            return cx.notify();
        }
        let mut args = words(&["channel", "add", &name, kind, "--secret-stdin"]);
        if kind == "email" {
            let to = self.recipients.read(cx).value().to_string();
            let to = to
                .split([',', ';'])
                .map(str::trim)
                .filter(|to| !to.is_empty());
            args.extend(to.map(|to| std::format!("--to={to}")));
        }
        self.secret
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.act(args, Some(secret), cx);
    }
}

fn key_of(entry: &Value) -> Option<(String, String)> {
    Some((
        entry["file"].as_str()?.to_string(),
        entry["name"].as_str()?.to_string(),
    ))
}

fn find<'a>(list: &'a Value, (file, name): &(String, String)) -> Option<&'a Value> {
    array(list, "jobs")
        .iter()
        .find(|job| job["file"] == file.as_str() && job["name"] == name.as_str())
}

/// What a finished action says: a run its result, anything else "Done".
fn notice(answer: &Value) -> Notice {
    let data = &answer["data"];
    let failed = answer["ok"] != true;
    let mut lines = match data["outcome"].as_str() {
        Some(word) => vec![outcome(word)],
        None if failed => Vec::new(),
        None => vec![text("workbench.jobs.done")],
    };
    if failed {
        lines.push(message(answer));
    }
    for warning in array(data, "warnings") {
        lines.extend(warning.as_str().map(str::to_string));
    }
    Notice {
        text: lines.join("\n"),
        failed,
    }
}

fn target(job: &Value) -> String {
    let connection = job["connection"].as_str().unwrap_or("-");
    match job["database"].as_str() {
        Some(database) => std::format!("{connection} / {database}"),
        None => connection.to_string(),
    }
}

/// The job's own SQL, file or command.
fn work_text(job: &Value) -> String {
    let task = &job["task"];
    let mut out = match (task["sql"].as_str(), task["file"].as_str()) {
        (Some(sql), _) => sql.to_string(),
        (None, Some(file)) => file.to_string(),
        (None, None) => array(task, "args")
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" "),
    };
    if let Some(output) = task["output"].as_str() {
        out.push_str(&std::format!("\n→ {output}"));
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_failed_run_is_not_shown_as_done() {
        let answer = json!({
            "ok": false,
            "data": { "outcome": "unknown" },
            "error": { "message": "connection lost" }
        });
        let notice = notice(&answer);
        assert!(notice.failed);
        assert!(notice.text.contains("connection lost"));
    }

    #[test]
    fn a_connections_name_becomes_a_job_name() {
        assert_eq!(job_name("Drift: Shop (prod)"), "drift-shop-prod");
        assert_eq!(job_name("注文"), "");
    }

    #[test]
    fn jobs_with_one_name_in_two_files_stay_apart() {
        let list = json!({ "jobs": [
            { "file": "/a", "name": "late", "connection": "one" },
            { "file": "/b", "name": "late", "connection": "two" },
        ]});
        let found = find(&list, &("/b".into(), "late".into())).unwrap();
        assert_eq!(found["connection"], "two");
    }
}
