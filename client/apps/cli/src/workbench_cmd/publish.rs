//! `sqlly-cli publish`: a notebook as a report people open in a browser.
//!
//! Nothing is sent and no file is replaced without `--yes`. A refresh that
//! cannot finish leaves the old report where it is and sends nothing.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use sqlly_core::MaskingOverrides;
use sqlly_core::credential_proxy::ProxyCatalog;
use sqlly_services::audit_trail::{self, AuditAction, AuditEntry};
use sqlly_services::delivery::{Attachment, Channel, Message, deliver};
use sqlly_services::masking::MaskingRules;
use sqlly_services::notebook::cells::parameter::escape_markdown;
use sqlly_services::notebook::run_details::details_of;
use sqlly_services::notebook::run_record::RunTrigger;
use sqlly_services::notebook::{
    CellOutput, CellStatus, Dialects, ExecClass, NotebookDoc, ResolvedParams,
};
use sqlly_services::publish::build::{BuildInput, Published, build, mask_formats, params_of_run};
use sqlly_services::publish::live::{
    self, LiveAnswer, LiveReply, LiveRequest, LiveStatement, Package, live_page, refusal, values,
};
use sqlly_services::publish::page::{data, render, script_hash};
use sqlly_services::publish::spec::{PublishSpec, sidecar, source_of};
use sqlly_services::publish::{Manifest, PublishLabels};
use sqlly_services::report::{RenderOptions, ReportLabels};

use crate::agent::connections::{CliErrorHint as _, StoreFile, load_store, store_path};
use crate::agent::notebook::records::{NotebookKey, RunsDir, notebooks_root, write_private};
use crate::agent::notebook::remap::{self, Mapping, SlotTarget, Slots};
use crate::agent::notebook::runner::{self, CellLine, RunArgs, RunEnv};
use crate::agent::notebook::source;
use crate::agent::{CliError, ExitCode, emit};

/// Boxed in the command list: the parser keeps every variant on the stack.
#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, clap::Subcommand)]
enum Action {
    /// Write a first settings file beside the notebook, from a recorded run.
    Init {
        notebook: PathBuf,
        #[arg(long, default_value = "latest")]
        run: String,
        /// Replace settings that are already there.
        #[arg(long)]
        yes: bool,
    },
    /// List what the report holds and what is kept back. Writes nothing.
    Preview {
        notebook: PathBuf,
        /// `latest`, `latest~N`, or the id of a recorded run.
        #[arg(long, default_value = "latest")]
        run: String,
    },
    /// Write the report as one HTML file, from a recorded run.
    Build {
        notebook: PathBuf,
        #[arg(long)]
        out: PathBuf,
        #[arg(long, default_value = "latest")]
        run: String,
        /// Replace the file if it is already there.
        #[arg(long)]
        yes: bool,
    },
    /// Write the package a team server runs as a live report.
    Bundle {
        notebook: PathBuf,
        #[arg(long)]
        out: PathBuf,
        /// Replace the file if it is already there.
        #[arg(long)]
        yes: bool,
    },
    /// Run the notebook again, write the report, and send it.
    Refresh(Box<RefreshArgs>),
    /// Used by the team server: a request on standard input, a page on
    /// standard output.
    #[command(hide = true)]
    Live,
}

#[derive(Debug, clap::Args)]
struct RefreshArgs {
    notebook: PathBuf,
    /// The HTML file to write.
    #[arg(long)]
    out: PathBuf,
    /// Parameter value, `name=value`. Repeat for more.
    #[arg(long = "param", value_name = "NAME=VALUE")]
    params: Vec<String>,
    /// Map a connection slot to a saved connection, `slot=<name or id>`.
    #[arg(long = "connection", value_name = "SLOT=CONNECTION")]
    connections: Vec<String>,
    /// Allow connections marked production (read-only cells only).
    #[arg(long)]
    allow_production: bool,
    /// Trust the notebook for this run when it is not trusted yet.
    #[arg(long)]
    trust: bool,
    /// Per-cell timeout in seconds when the cell sets none (0 = no limit).
    #[arg(long, default_value_t = 300)]
    timeout: u64,
    /// Send to Slack with this saved delivery secret.
    #[arg(long, value_name = "SECRET")]
    slack: Vec<String>,
    /// Send to Teams with this saved delivery secret.
    #[arg(long, value_name = "SECRET")]
    teams: Vec<String>,
    /// Send to a webhook with this saved delivery secret.
    #[arg(long, value_name = "SECRET")]
    webhook: Vec<String>,
    /// Send by email with this saved delivery secret; needs --to.
    #[arg(long, value_name = "SECRET", requires = "to")]
    email: Option<String>,
    #[arg(long, value_name = "ADDRESS", requires = "email")]
    to: Vec<String>,
    /// Address of the report, put in the message.
    #[arg(long, value_name = "URL")]
    link: Option<String>,
    /// Carry it out: replace the file and send the messages.
    #[arg(long)]
    yes: bool,
}

pub async fn run(args: Args, json: bool) -> ExitCode {
    let (text, result) = match args.action {
        // Owns standard output: only the reply may be written there.
        Action::Live => return serve_live().await,
        Action::Init { notebook, run, yes } => split(init(&notebook, &run, yes)),
        Action::Preview { notebook, run } => split(preview(&notebook, &run)),
        Action::Build {
            notebook,
            out,
            run,
            yes,
        } => split(build_file(&notebook, &out, &run, yes).await),
        Action::Bundle { notebook, out, yes } => split(bundle(&notebook, &out, yes)),
        Action::Refresh(args) => split(refresh(&args).await),
    };
    emit(json, text, result)
}

type Answer = Result<(String, Value), CliError>;

fn split(answer: Answer) -> (Option<String>, Result<Value, CliError>) {
    match answer {
        Ok((text, value)) => (Some(text), Ok(value)),
        Err(error) => (None, Err(error)),
    }
}

/// A finished run and everything the report needs to know about it.
struct Ran {
    doc: NotebookDoc,
    doc_hash: String,
    outputs: BTreeMap<String, CellOutput>,
    params: ResolvedParams,
    dialects: Dialects,
    overrides: BTreeMap<String, MaskingOverrides>,
}

impl Ran {
    fn publish(
        &self,
        spec: &PublishSpec,
        masking: &Masking,
        labels: &PublishLabels,
        report_labels: &ReportLabels,
    ) -> Result<Published, CliError> {
        build(&BuildInput {
            doc: &self.doc,
            outputs: &self.outputs,
            run_doc_hash: &self.doc_hash,
            spec,
            dialects: &self.dialects,
            params: &self.params,
            rules: &masking.rules,
            overrides: &self.overrides,
            masks: &masking.formats,
            labels,
            report_labels,
        })
        .map_err(|e| CliError::usage(e.to_string()))
    }
}

/// Per cell, the masking of the connection it ran on. A cell on no known
/// connection is an error: its masking would be unknown.
fn cell_masking(
    doc: &NotebookDoc,
    slots: &Slots,
    outputs: &BTreeMap<String, CellOutput>,
) -> Result<BTreeMap<String, MaskingOverrides>, CliError> {
    let mut out = BTreeMap::new();
    for cell in &doc.cells {
        if cell.exec_class() != ExecClass::Remote || !outputs.contains_key(&cell.id) {
            continue;
        }
        match slots.get(&Slots::key_for(doc, cell)) {
            Some(SlotTarget::Remote { profile, .. }) => {
                out.insert(cell.id.clone(), profile.masking.clone());
            }
            Some(SlotTarget::Local) => {}
            None => {
                return Err(CliError::not_found(
                    "the connection this run used is no longer saved, so its masking rules are not known",
                )
                .with_hint("run the notebook again on a saved connection"));
            }
        }
    }
    Ok(out)
}

/// What the app masks for this user.
struct Masking {
    rules: MaskingRules,
    /// Columns with a Mask format in the app's Settings.
    formats: Vec<String>,
}

/// The app's masking rules and Mask formats. Without a file the defaults
/// apply; a file that cannot be read stops the command, since it may mask more
/// than the defaults do.
fn masking() -> Result<Masking, CliError> {
    let folder = dirs::data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("SQLLY");
    read_masking(&folder)
}

fn read_masking(folder: &Path) -> Result<Masking, CliError> {
    let read = |name: &str| match std::fs::read_to_string(folder.join(name)) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(CliError::io(format!("cannot read {name}: {e}"))),
    };
    let rules = match read("masking-rules.json")? {
        Some(text) => serde_json::from_str(&text)
            .map_err(|e| CliError::io(format!("cannot read the masking rules: {e}")))?,
        None => MaskingRules::default(),
    };
    let formats = match read("result-formatting.json")? {
        Some(text) => mask_formats(&text)
            .map_err(|e| CliError::io(format!("cannot read the column formats: {e}")))?,
        None => Vec::new(),
    };
    Ok(Masking { rules, formats })
}

/// The recorded run `run` of the notebook.
fn recorded(notebook: &Path, run: &str) -> Result<Ran, CliError> {
    let doc = source::load_file(notebook)?.doc;
    let runs = RunsDir::new(notebooks_root());
    let key = NotebookKey::of_file(notebook, &runs)?;
    let record = runs
        .resolve_run(&key, run)
        .map_err(|e| e.with_hint("run the notebook first, or use `publish refresh`"))?;
    let outputs = runs
        .read_outputs(&key.scope, &record.run_id)
        .ok_or_else(|| {
            CliError::not_found("the results of this run are no longer kept")
                .with_hint("run the notebook again, or use `publish refresh`")
        })?;
    let details = details_of(&record);
    // The connections the run used, not the ones the notebook names today.
    let mut plain = doc.clone();
    for slot in &mut plain.connection_refs {
        slot.profile_id = None;
    }
    let mappings: Vec<Mapping> = details
        .connections
        .iter()
        .filter_map(|(slot, summary)| {
            Some(Mapping {
                slot: (!slot.is_empty()).then(|| slot.clone()),
                connection: summary.profile_id.clone()?,
            })
        })
        .collect();
    let store = load_store(&store_path())?;
    let known = |m: &Mapping| {
        store
            .profiles
            .iter()
            .any(|p| p.id.0.to_string() == m.connection)
    };
    let mappings: Vec<Mapping> = mappings.into_iter().filter(|m| known(m)).collect();
    let slots = remap::resolve(&plain, &mappings, &store)?;
    Ok(Ran {
        doc_hash: record.doc_hash.clone(),
        params: params_of_run(&doc, &details.parameters),
        overrides: cell_masking(&doc, &slots, &outputs)?,
        dialects: slots.dialects(),
        outputs,
        doc,
    })
}

fn read_spec(notebook: &Path) -> Result<PublishSpec, CliError> {
    let path = sidecar(notebook);
    let text = std::fs::read_to_string(&path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            CliError::not_found(format!("{} is not there", path.display())).with_hint(
                "choose what to show in the app under Publish, or run `sqlly-cli publish init`",
            )
        } else {
            CliError::io(format!("cannot read {}: {e}", path.display()))
        }
    })?;
    PublishSpec::from_json(&text).map_err(|e| CliError::usage(format!("{}: {e}", path.display())))
}

fn may_replace(path: &Path, yes: bool) -> Result<(), CliError> {
    if path.exists() && !yes {
        return Err(CliError::policy(
            format!("{} is already there", path.display()),
            Some("add --yes to replace it".into()),
        ));
    }
    Ok(())
}

fn write_file(path: &Path, bytes: &[u8]) -> Result<(), CliError> {
    use std::io::Write as _;
    crate::fs_atomic::write_atomic(path, |file| file.write_all(bytes))
        .map_err(|e| CliError::io(format!("{e:#}")))
}

fn init(notebook: &Path, run: &str, yes: bool) -> Answer {
    let path = sidecar(notebook);
    may_replace(&path, yes)?;
    let ran = recorded(notebook, run)?;
    let spec = PublishSpec::propose(&ran.doc, &ran.outputs);
    write_file(&path, spec.to_json().as_bytes())?;
    Ok((
        format!(
            "Wrote {} with {} cells. Edit it, then run `publish preview`.",
            path.display(),
            spec.cells.len()
        ),
        json!({"settings": path, "cells": spec.cells.len()}),
    ))
}

fn html(report: &Published) -> String {
    render(
        report,
        None,
        &PublishLabels::default(),
        &RenderOptions::default(),
    )
}

fn from_record(notebook: &Path, run: &str) -> Result<Published, CliError> {
    let spec = read_spec(notebook)?;
    recorded(notebook, run)?.publish(
        &spec,
        &masking()?,
        &PublishLabels::default(),
        ReportLabels::english(),
    )
}

fn preview(notebook: &Path, run: &str) -> Answer {
    let report = from_record(notebook, run)?;
    Ok((
        manifest_text(&report.manifest),
        manifest_json(&report.manifest),
    ))
}

async fn build_file(notebook: &Path, out: &Path, run: &str, yes: bool) -> Answer {
    may_replace(out, yes)?;
    let report = from_record(notebook, run)?;
    audit(AuditAction::Export, out.display().to_string(), &report).await?;
    write_file(out, html(&report).as_bytes())?;
    let mut value = manifest_json(&report.manifest);
    value["file"] = json!(out);
    Ok((
        format!(
            "{}\nWrote {}",
            manifest_text(&report.manifest),
            out.display()
        ),
        value,
    ))
}

fn bundle(notebook: &Path, out: &Path, yes: bool) -> Answer {
    may_replace(out, yes)?;
    let doc = source::load_file(notebook)?.doc;
    let spec = read_spec(notebook)?;
    let store = load_store(&store_path())?;
    let slots = remap::resolve(&doc, &[], &store)?;
    let mut overrides = BTreeMap::new();
    for cell in &doc.cells {
        if cell.exec_class() != ExecClass::Remote {
            continue;
        }
        let key = Slots::key_for(&doc, cell);
        match slots.get(&key) {
            Some(SlotTarget::Remote { profile, .. }) => {
                overrides.insert(key, profile.masking.clone());
            }
            Some(SlotTarget::Local) => {}
            None => {
                return Err(CliError::not_found(format!(
                    "connection slot {key:?} has no saved connection here, so its masking rules are not known"
                )));
            }
        }
        // Left out, the server would have to guess.
        let key = Slots::key_for(&doc, cell);
        if !spec.server_connections.contains_key(&key) && !key.is_empty() {
            return Err(CliError::usage(format!(
                "server_connections does not say which connection of the server slot {key:?} uses"
            )));
        }
    }
    let masking = masking()?;
    let package = Package::new(&doc, &spec, &masking.rules, overrides, masking.formats)
        .map_err(|e| CliError::usage(e.to_string()))?;
    let bytes =
        serde_json::to_vec_pretty(&package).map_err(|e| CliError::internal(e.to_string()))?;
    if bytes.len() > live::MAX_PACKAGE_BYTES {
        return Err(CliError::usage(
            "the package is larger than a team server takes",
        ));
    }
    write_file(out, &bytes)?;
    Ok((
        format!(
            "Wrote {}. It holds the notebook with its SQL, for the server only: an administrator adds it on the server's Reports page.",
            out.display()
        ),
        json!({"file": out, "bytes": bytes.len()}),
    ))
}

impl RefreshArgs {
    fn channels(&self) -> Vec<Channel> {
        let named = |names: &[String], make: fn(String) -> Channel| {
            names.iter().cloned().map(make).collect::<Vec<_>>()
        };
        let mut out = named(&self.slack, |secret| Channel::Slack { secret });
        out.extend(named(&self.teams, |secret| Channel::Teams { secret }));
        out.extend(named(&self.webhook, |secret| Channel::Webhook { secret }));
        out.extend(self.email.clone().map(|secret| Channel::Email {
            secret,
            to: self.to.clone(),
        }));
        out
    }
}

/// A channel as the plan names it: the secret's name, never the secret.
fn channel_text(channel: &Channel) -> String {
    match channel {
        Channel::Slack { secret } => format!("Slack ({secret})"),
        Channel::Teams { secret } => format!("Teams ({secret})"),
        Channel::Webhook { secret } => format!("webhook ({secret})"),
        Channel::Email { secret, to } => format!("email to {} ({secret})", to.join(", ")),
    }
}

async fn refresh(args: &RefreshArgs) -> Answer {
    let channels = args.channels();
    if !args.yes && (!channels.is_empty() || args.out.exists()) {
        let mut plan = format!("Plan (nothing ran):\n  run {}", args.notebook.display());
        let _ = write!(plan, "\n  write {}", args.out.display());
        for channel in &channels {
            let _ = write!(plan, "\n  send to {}", channel_text(channel));
        }
        return Err(CliError::policy(
            plan,
            Some("add --yes to carry it out".into()),
        ));
    }
    let env = RunEnv {
        store: load_store(&store_path())?,
        runs: RunsDir::new(notebooks_root()),
        trigger: RunTrigger::Cli,
    };
    carry_out(args, &channels, &masking()?, &env).await
}

async fn carry_out(
    args: &RefreshArgs,
    channels: &[Channel],
    masking: &Masking,
    env: &RunEnv,
) -> Answer {
    let spec = read_spec(&args.notebook)?;
    let mut run_args = RunArgs::new(args.notebook.clone());
    run_args.params = args.params.clone();
    run_args.connections = args.connections.clone();
    run_args.allow_production = args.allow_production;
    run_args.trust = args.trust;
    run_args.timeout = args.timeout;
    let ran = run_notebook(&run_args, env).await?;
    check_whole(&ran, &spec)?;
    let report = ran.publish(
        &spec,
        masking,
        &PublishLabels::default(),
        ReportLabels::english(),
    )?;
    let page = html(&report);
    audit(AuditAction::Export, args.out.display().to_string(), &report).await?;
    write_file(&args.out, page.as_bytes())?;

    let message = message(&report, &args.out, page, args.link.clone());
    let mut sent = Vec::new();
    let mut failed = Vec::new();
    for channel in channels {
        let name = channel_text(channel);
        // One channel that fails must not keep the others from getting it.
        let result = match audit(AuditAction::Delivery, name.clone(), &report).await {
            Ok(()) => deliver(channel, &message).await.map_err(|e| e.to_string()),
            Err(e) => Err(e.body.message),
        };
        match result {
            Ok(()) => sent.push(name),
            Err(error) => failed.push(format!("{name}: {error}")),
        }
    }
    if !failed.is_empty() {
        return Err(CliError::io(format!(
            "wrote {}, sent to {} of {} places; {}",
            args.out.display(),
            sent.len(),
            channels.len(),
            failed.join("; ")
        )));
    }
    let mut value = manifest_json(&report.manifest);
    value["file"] = json!(args.out);
    value["sent"] = json!(sent);
    let mut text = format!(
        "{}\nWrote {}",
        manifest_text(&report.manifest),
        args.out.display()
    );
    for name in sent {
        let _ = write!(text, "\nSent to {name}");
    }
    Ok((text, value))
}

/// Run every cell. Anything short of a full, clean run is an error, so what
/// is published is never half old and half new.
async fn run_notebook(args: &RunArgs, env: &RunEnv) -> Result<Ran, CliError> {
    run_listed(args, env, &mut Vec::new()).await
}

/// The same, with the statements it sent in `sent`, also when it fails.
async fn run_listed(
    args: &RunArgs,
    env: &RunEnv,
    sent: &mut Vec<LiveStatement>,
) -> Result<Ran, CliError> {
    let doc = source::load_file(&args.file)?.doc;
    let mappings = remap::parse_mappings(&doc, &args.connections)?;
    let slots = remap::resolve(&doc, &mappings, &env.store)?;
    let report = runner::run(args, env).await?;
    sent.extend(statements(&doc, &slots, &report.cells));
    let summary = &report.summary;
    if summary.interrupted {
        return Err(CliError::cancelled(
            "stopped before the end; the report was not changed",
        ));
    }
    if summary.has_errors() {
        let cells: BTreeSet<&str> = summary
            .failed
            .iter()
            .chain(&summary.blocked)
            .chain(&summary.canceled)
            .map(String::as_str)
            .collect();
        return Err(CliError::sql(format!(
            "these cells did not finish: {}; the report was not changed",
            cells.into_iter().collect::<Vec<_>>().join(", ")
        ))
        .with_hint("`sqlly-cli notebook run` shows what went wrong"));
    }
    if summary.assertions.failed > 0 {
        let message = format!(
            "{} data checks failed; the report was not changed",
            summary.assertions.failed
        );
        return Err(CliError {
            exit: ExitCode::AssertionFailed,
            ..CliError::sql(message)
        });
    }
    let record = report
        .record
        .ok_or_else(|| CliError::internal("the run left no record"))?;
    Ok(Ran {
        doc_hash: record.doc_hash,
        overrides: cell_masking(&doc, &slots, &report.outputs)?,
        dialects: slots.dialects(),
        outputs: report.outputs,
        params: report.params,
        doc,
    })
}

/// What a run sent to databases, from what it says of its cells.
fn statements(doc: &NotebookDoc, slots: &Slots, cells: &[CellLine]) -> Vec<LiveStatement> {
    cells
        .iter()
        .filter(|line| {
            matches!(
                line.status,
                CellStatus::Fresh | CellStatus::Partial | CellStatus::Failed
            )
        })
        .filter_map(|line| {
            let cell = doc.cells.iter().find(|c| c.id == line.cell_id)?;
            if cell.exec_class() != ExecClass::Remote {
                return None;
            }
            let Some(SlotTarget::Remote { profile, .. }) = slots.get(&Slots::key_for(doc, cell))
            else {
                return None;
            };
            Some(LiveStatement {
                cell: line.cell.clone(),
                connection: profile.name.clone(),
                database: profile.database.clone(),
                engine: profile.database_type,
                sql: cell.source.clone(),
                ok: line.status != CellStatus::Failed,
                rows: line.rows,
                elapsed_ms: line.elapsed_ms,
            })
        })
        .collect()
}

/// Refuse a run that has no result for a chosen cell, such as a chart over a
/// cell only the app runs. Without this the new report would lack it, and
/// nobody who opens it could tell.
fn check_whole(ran: &Ran, spec: &PublishSpec) -> Result<(), CliError> {
    let missing: Vec<&str> = ran
        .doc
        .cells
        .iter()
        .filter(|cell| !cell.collapsed && spec.cells.iter().any(|c| c.id == cell.id))
        .filter(|cell| {
            source_of(&ran.doc, cell).is_some_and(|source| !ran.outputs.contains_key(&source.id))
        })
        .map(|cell| cell.relation_name())
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(CliError::usage(format!(
        "the command line has no result for these cells: {}; the report was not changed",
        missing.join(", ")
    ))
    .with_hint("take them out of the report, or run the notebook and publish it in the app"))
}

/// The message: the data's age, and the takeaways. Values from a database
/// are escaped, so none can become a link or call out to a channel.
fn message(report: &Published, file: &Path, page: String, link: Option<String>) -> Message {
    let mut markdown = match report.as_of {
        Some(at) => format!("Data from {}\n", at.format("%Y-%m-%d %H:%M UTC")),
        None => "The age of this data is not known\n".to_string(),
    };
    for item in &report.items {
        if let Some(takeaway) = &item.takeaway {
            let _ = write!(
                markdown,
                "\n- **{}**: {}",
                escape_markdown(&item.title),
                escape_markdown(takeaway)
            );
        }
    }
    Message {
        title: report.title.clone(),
        markdown,
        link,
        attachments: vec![Attachment {
            file_name: file.file_name().map_or_else(
                || "report.html".to_string(),
                |n| n.to_string_lossy().into_owned(),
            ),
            media_type: "text/html".into(),
            bytes: page.into_bytes(),
        }],
    }
}

/// Written before the act, which does not happen when this fails.
async fn audit(action: AuditAction, subject: String, report: &Published) -> Result<(), CliError> {
    let entry = AuditEntry {
        at: chrono::Utc::now(),
        action,
        actor: std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_else(|_| "unknown".into()),
        connection_id: None,
        connection_name: None,
        database: None,
        sql_sha256: None,
        sql_redacted: None,
        rows: Some(report.manifest.rows()),
        subject: Some(subject),
        reason: None,
    };
    tokio::task::spawn_blocking(move || audit_trail::record(entry))
        .await
        .map_err(|e| CliError::internal(e.to_string()))?
        .map_err(|e| {
            CliError::io(format!(
                "nothing was written or sent: the audit trail failed: {e}"
            ))
        })
}

fn manifest_text(manifest: &Manifest) -> String {
    let mut out = format!("{}\n", manifest.title);
    let _ = match manifest.as_of {
        Some(at) => writeln!(out, "Data from {}", at.format("%Y-%m-%d %H:%M UTC")),
        None => writeln!(out, "The age of this data is not known"),
    };
    out.push_str("In the report:\n");
    for cell in &manifest.cells {
        let _ = write!(out, "  {} ({})", cell.name, cell.kind);
        if !cell.columns.is_empty() {
            let _ = write!(out, ": {} rows of {}", cell.rows, cell.columns.join(", "));
            if let Some(of) = cell.of {
                let _ = write!(out, " (first {} of {of})", cell.rows);
            }
            if cell.unpivoted {
                out.push_str("; its rows, not the pivot the query asks for");
            }
            if cell.unsorted {
                out.push_str(
                    "; not sorted or grouped as in the notebook, use ORDER BY in the query",
                );
            }
        }
        if !cell.drawn_from.is_empty() {
            let _ = write!(out, ": drawn from {}", cell.drawn_from.join(", "));
        }
        out.push('\n');
    }
    if !manifest.filters.is_empty() {
        let _ = writeln!(out, "Filters: {}", manifest.filters.join(", "));
    }
    if !manifest.parameters.is_empty() {
        let _ = writeln!(out, "Parameters shown: {}", manifest.parameters.join(", "));
    }
    if !manifest.held.is_empty() {
        out.push_str("Kept back:\n");
        for held in &manifest.held {
            let place = [held.cell.as_deref(), held.name.as_deref()];
            let place: Vec<&str> = place.into_iter().flatten().collect();
            let _ = writeln!(out, "  {}: {}", place.join(" / "), held.reason.text());
        }
    }
    out.trim_end().to_string()
}

fn manifest_json(manifest: &Manifest) -> Value {
    json!({
        "title": manifest.title,
        "data_from": manifest.as_of,
        "rows": manifest.rows(),
        "cells": manifest.cells.iter().map(|c| json!({
            "name": c.name, "kind": c.kind, "columns": c.columns,
            "drawn_from": c.drawn_from, "rows": c.rows, "of": c.of,
            "unsorted": c.unsorted, "unpivoted": c.unpivoted,
        })).collect::<Vec<_>>(),
        "filters": manifest.filters,
        "parameters": manifest.parameters,
        "held": manifest.held.iter().map(|h| json!({
            "cell": h.cell, "name": h.name, "reason": h.reason.text(),
        })).collect::<Vec<_>>(),
    })
}

/// Answer one request of the team server. The reason for a failure goes to
/// standard error, the server's log: it can quote a query, so the viewer only
/// gets a code.
/// Why there is no live report: a code for the viewer, and the reason for the
/// server's log.
struct Stopped {
    code: &'static str,
    error: CliError,
}

impl From<CliError> for Stopped {
    fn from(error: CliError) -> Self {
        let code = if error.exit == ExitCode::AssertionFailed {
            refusal::CHECKS
        } else {
            refusal::FAILED
        };
        Self { code, error }
    }
}

async fn serve_live() -> ExitCode {
    let mut statements = Vec::new();
    let reply = match live_reply(&mut statements).await {
        Ok(reply) => reply,
        Err(Stopped { code, error }) => {
            eprintln!("live report: {}", error.body.message);
            LiveReply::refused(code, None)
        }
    };
    let Ok(bytes) = serde_json::to_vec(&LiveAnswer { reply, statements }) else {
        return ExitCode::Error;
    };
    use std::io::Write as _;
    let mut out = std::io::stdout();
    if out.write_all(&bytes).and_then(|()| out.flush()).is_err() {
        return ExitCode::Error;
    }
    ExitCode::Ok
}

async fn live_reply(sent: &mut Vec<LiveStatement>) -> Result<LiveReply, Stopped> {
    let text = tokio::task::spawn_blocking(|| std::io::read_to_string(std::io::stdin()))
        .await
        .map_err(|e| CliError::internal(e.to_string()))?
        .map_err(|e| CliError::io(e.to_string()))?;
    let mut request: LiveRequest =
        serde_json::from_str(&text).map_err(|_| CliError::usage("the request cannot be read"))?;
    // Check the package as if it came from a file.
    let package =
        serde_json::to_string(&request.package).map_err(|e| CliError::internal(e.to_string()))?;
    request.package = Package::from_json(&package).map_err(|e| Stopped {
        code: refusal::PACKAGE,
        error: CliError::usage(e.to_string()),
    })?;
    let supplied = match values(&request) {
        Ok(values) => values,
        Err(refused) => return Ok(refused),
    };

    // The server gives each request its own folder and removes it after.
    if std::env::var_os("SQLLY_NOTEBOOK_DATA_DIR").is_none_or(|v| v.is_empty()) {
        return Err(CliError::usage("SQLLY_NOTEBOOK_DATA_DIR is not set").into());
    }
    let credentials = std::env::var_os("SQLLY_ENGINE_PROXY_CREDENTIALS")
        .ok_or_else(|| CliError::usage("SQLLY_ENGINE_PROXY_CREDENTIALS is not set"))?;
    let credentials = std::fs::read_to_string(credentials)
        .map_err(|e| CliError::io(format!("cannot read the credential file: {e}")))?;
    let catalog = ProxyCatalog::from_credential_text(&credentials)
        .map_err(|e| CliError::connection(e.to_string()))?;
    let folder = notebooks_root();
    let file = folder.join("report.sqllynb");
    let set = folder.join("values.json");
    let write = |path: &Path, text: &str| {
        write_private(path, text.as_bytes()).map_err(|e| CliError::io(e.to_string()))
    };
    write(&file, &request.package.notebook.to_canonical_json())?;
    let supplied: BTreeMap<String, Value> = supplied
        .iter()
        .map(|(name, value)| (name.clone(), value.to_json()))
        .collect();
    write(&set, &json!({"params": supplied}).to_string())?;

    let mut spec = request.package.spec.clone();
    if let Some(most) = request.max_rows {
        spec.max_rows = spec.max_rows.min(most.max(1));
    }
    let mut args = RunArgs::new(file);
    args.param_set = Some(set);
    args.connections = spec
        .server_connections
        .iter()
        .map(|(slot, name)| match slot.as_str() {
            "" => name.clone(),
            slot => format!("{slot}={name}"),
        })
        .collect();
    // An administrator added the package, and the credentials are the ones
    // of the profile's read-only grant. Nothing of the run is kept.
    args.trust = true;
    args.allow_production = true;
    args.retain = 0;
    args.max_rows = Some(sqlly_services::publish::spec::MAX_ROWS);
    let env = RunEnv {
        store: StoreFile {
            version: 1,
            profiles: catalog.profiles,
            environments: Vec::new(),
            clients: Vec::new(),
            projects: Vec::new(),
            tunnel_profiles: Vec::new(),
            groups_checked: false,
        },
        runs: RunsDir::new(folder),
        trigger: RunTrigger::Cli,
    };
    let mut ran = run_listed(&args, &env, sent).await?;
    check_whole(&ran, &spec).map_err(|error| Stopped {
        code: refusal::INCOMPLETE,
        error,
    })?;
    let masking = Masking {
        rules: live::rules(&request.package.masking),
        formats: request.package.masks.clone(),
    };
    for cell in &ran.doc.cells {
        let Some(server) = ran.overrides.get_mut(&cell.id) else {
            continue;
        };
        let author = request
            .package
            .overrides
            .get(&Slots::key_for(&ran.doc, cell));
        *server = live::both(author, server);
    }
    let (labels, report_labels) = request.package.page_labels();
    let mut report = ran.publish(&spec, &masking, &labels, &report_labels)?;
    // A value the embedding site fixed is not told to the viewer; the
    // pickers show the others.
    if request.embedded {
        report.parameters.clear();
    }
    let page = live_page(
        &request,
        &ran.params,
        (labels.yes.as_str(), labels.no.as_str()),
    );
    let options = RenderOptions {
        labels: report_labels,
        language: request.package.language.clone(),
        ..RenderOptions::default()
    };
    Ok(LiveReply::Page {
        html: render(&report, Some(&page), &labels, &options),
        script_hash: script_hash(),
        data: data(&report),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;

    #[derive(clap::Parser)]
    struct Line {
        #[command(flatten)]
        args: Args,
    }

    fn refresh_args(rest: &[&str]) -> RefreshArgs {
        let line = ["publish", "refresh"].iter().chain(rest);
        match Line::try_parse_from(line).expect("parses").args.action {
            Action::Refresh(args) => *args,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn email_needs_someone_to_send_to() {
        let line = |rest: &[&str]| {
            let start = ["publish", "refresh", "n.sqllynb", "--out", "r.html"];
            Line::try_parse_from(start.iter().chain(rest)).is_ok()
        };
        assert!(line(&["--email", "ops", "--to", "a@example.com"]));
        assert!(!line(&["--email", "ops"]));
        assert!(!line(&["--to", "a@example.com"]));
    }

    #[tokio::test]
    async fn sending_or_replacing_needs_yes_and_runs_nothing_before_it() {
        let dir = tempfile::tempdir().unwrap();
        let notebook = dir.path().join("n.sqllynb");
        // Not a notebook: running it would fail in another way.
        std::fs::write(&notebook, "x").unwrap();
        let spec = PublishSpec {
            title: "T".into(),
            ..PublishSpec::default()
        };
        std::fs::write(sidecar(&notebook), spec.to_json()).unwrap();
        let out = dir.path().join("r.html");
        let (notebook, out_text) = (
            notebook.to_str().unwrap().to_string(),
            out.to_str().unwrap().to_string(),
        );
        let args = refresh_args(&[&notebook, "--out", &out_text, "--slack", "team"]);
        let error = refresh(&args).await.unwrap_err();
        assert_eq!(error.exit, ExitCode::PolicyRefused);
        assert!(error.body.message.contains("Slack (team)"));

        std::fs::write(&out, "the old report").unwrap();
        let args = refresh_args(&[&notebook, "--out", &out_text]);
        assert_eq!(
            refresh(&args).await.unwrap_err().exit,
            ExitCode::PolicyRefused
        );
        // Allowed, it fails to run, and the old report stays.
        let args = refresh_args(&[&notebook, "--out", &out_text, "--yes"]);
        let env = RunEnv {
            store: StoreFile {
                version: 1,
                profiles: vec![],
                environments: vec![],
                clients: vec![],
                projects: vec![],
                tunnel_profiles: vec![],
                groups_checked: false,
            },
            runs: RunsDir::new(dir.path().join("runs")),
            trigger: RunTrigger::Cli,
        };
        let masking = read_masking(dir.path()).unwrap();
        assert!(carry_out(&args, &[], &masking, &env).await.is_err());
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "the old report");
    }

    #[test]
    fn masking_that_cannot_be_read_stops_the_command() {
        let dir = tempfile::tempdir().unwrap();
        let none = read_masking(dir.path()).unwrap();
        assert_eq!(none.rules, MaskingRules::default());
        assert!(none.formats.is_empty());
        let formats = dir.path().join("result-formatting.json");
        let text = r#"{"columnOverrides": {"card": {"kind": "mask"}}}"#;
        std::fs::write(&formats, text).unwrap();
        assert_eq!(read_masking(dir.path()).unwrap().formats, ["card"]);
        std::fs::write(&formats, "{").unwrap();
        assert!(read_masking(dir.path()).is_err());
        std::fs::remove_file(&formats).unwrap();
        std::fs::write(dir.path().join("masking-rules.json"), "{").unwrap();
        assert!(read_masking(dir.path()).is_err());
    }

    #[test]
    fn a_chosen_cell_without_a_result_stops_the_refresh() {
        use sqlly_services::notebook::{Cell, CellKind};
        use sqlly_services::publish::CellChoice;
        let mut doc = NotebookDoc::empty("nb", "Sales");
        doc.cells.push(Cell::new(
            "prepared",
            CellKind::Transform,
            Default::default(),
        ));
        let mut chart = Cell::new("chart", CellKind::Table, Default::default());
        chart.spec = json!({"input": "prepared"});
        doc.cells.push(chart);
        let mut ran = Ran {
            doc,
            doc_hash: String::new(),
            outputs: BTreeMap::new(),
            params: ResolvedParams::default(),
            dialects: Slots::default().dialects(),
            overrides: BTreeMap::new(),
        };
        let mut spec = PublishSpec::default();
        assert!(check_whole(&ran, &spec).is_ok());
        spec.cells.push(CellChoice {
            id: "chart".into(),
            ..CellChoice::default()
        });
        let error = check_whole(&ran, &spec).unwrap_err();
        assert!(error.body.message.contains("chart"));
        ran.doc.cells[1].collapsed = true;
        assert!(check_whole(&ran, &spec).is_ok());
    }

    #[test]
    fn a_failed_check_is_told_apart_from_a_failed_run() {
        let failed = CliError {
            exit: ExitCode::AssertionFailed,
            ..CliError::sql("1 data checks failed")
        };
        assert_eq!(Stopped::from(failed).code, refusal::CHECKS);
        let failed = CliError::sql("the database said no");
        assert_eq!(Stopped::from(failed).code, refusal::FAILED);
    }

    #[test]
    fn the_statements_of_a_run_are_listed_without_parameter_values() {
        use sqlly_services::notebook::{Cell, CellKind};
        let mut doc = NotebookDoc::empty("nb", "Sales");
        for id in ["ran", "broke", "waited"] {
            let mut cell = Cell::new(id, CellKind::Sql, Default::default());
            cell.source = format!("SELECT '{id}' WHERE pin = {{{{param.pin}}}}");
            doc.cells.push(cell);
        }
        doc.cells
            .push(Cell::new("local", CellKind::Transform, Default::default()));
        let profile = sqlly_core::ConnectionProfile::sql_login(
            "Warehouse",
            "localhost",
            "reader",
            sqlly_core::SecretRef {
                provider: sqlly_core::SecretProvider::InMemory,
                key: "k".into(),
            },
        );
        let mut slots = Slots::default();
        slots.targets.insert(
            Slots::key_for(&doc, &doc.cells[0]),
            SlotTarget::Remote {
                profile: Box::new(profile),
                production: false,
            },
        );
        let line = |id: &str, status| CellLine {
            cell_id: id.into(),
            cell: id.into(),
            kind: "sql".into(),
            status,
            rows: (status == CellStatus::Fresh).then_some(3),
            elapsed_ms: None,
            note: None,
            warehouse_stats: None,
        };
        let sent = statements(
            &doc,
            &slots,
            &[
                line("ran", CellStatus::Fresh),
                line("broke", CellStatus::Failed),
                line("waited", CellStatus::Blocked),
                line("local", CellStatus::Fresh),
            ],
        );
        let found: Vec<_> = sent
            .iter()
            .map(|s| (s.cell.as_str(), s.ok, s.rows))
            .collect();
        assert_eq!(found, [("ran", true, Some(3)), ("broke", false, None)]);
        assert_eq!(sent[0].connection, "Warehouse");
        assert!(sent[0].sql.contains("{{param.pin}}"));
    }

    #[test]
    fn a_message_cannot_carry_markup_from_the_data() {
        let report = Published {
            title: "T".into(),
            layout: Default::default(),
            brand: Default::default(),
            items: vec![sqlly_services::publish::build::Item {
                title: "Sales".into(),
                view: sqlly_services::publish::build::View::Markdown(String::new()),
                source: None,
                takeaway: Some("highest for [x](https://evil.example)".into()),
                unsorted: false,
                unpivoted: false,
            }],
            filters: vec![],
            parameters: vec![],
            as_of: None,
            manifest: Manifest {
                title: "T".into(),
                brand: String::new(),
                as_of: None,
                cells: vec![],
                filters: vec![],
                parameters: vec![],
                held: vec![],
            },
        };
        let sent = message(&report, Path::new("r.html"), "<html>".into(), None);
        assert!(!sent.markdown.contains("](https"));
        assert!(sent.markdown.contains("not known"));
        assert_eq!(sent.attachments[0].file_name, "r.html");
    }
}
