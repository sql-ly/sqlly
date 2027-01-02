//! `audit`: check the audit log, look through it, copy it out, and keep a
//! copy of it in another system.

use std::io::{BufRead as _, BufWriter, Write as _};
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Value, json};
use sqlly_services::audit_trail::export::{self, Filter, Format, parse_moment};
use sqlly_services::audit_trail::forward::{
    self, ForwardError, KeyringSecrets, SecretStore, WebhookFormat,
};
use sqlly_services::audit_trail::verify::{self, Anchor};
use sqlly_services::audit_trail::{AuditAction, AuditEntry, AuditError, Trail};
use uuid::Uuid;

use crate::agent::{CliError, ExitCode, emit, emit_incomplete};

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Read the log in this folder, such as a copy, instead of this computer's.
    #[arg(long, global = true, value_name = "FOLDER")]
    dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

impl Args {
    /// An export is itself recorded.
    pub fn saves(&self) -> bool {
        match &self.command {
            Command::Verify { .. } | Command::Head | Command::List { .. } => false,
            Command::Forward(ForwardCommand::Status) => false,
            Command::Export { .. } | Command::Forward(_) => true,
        }
    }
}

#[derive(Debug, clap::Subcommand)]
enum Command {
    /// Check the chain for edited, removed, reordered and cut-off entries.
    ///
    /// The chain alone cannot show that someone rewrote all of it. Pass a
    /// head you noted down elsewhere to rule that out up to that entry.
    Verify {
        /// An earlier output of `audit head`.
        #[arg(long, value_name = "SEQ:HASH")]
        head: Option<Anchor>,
    },
    /// Print the newest entry's number and hash, to keep somewhere else, and
    /// how much space the log takes.
    Head,
    /// Show the newest entries.
    List {
        #[command(flatten)]
        filter: FilterArgs,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Copy the log to a file. The export is itself recorded.
    Export {
        #[command(flatten)]
        filter: FilterArgs,
        #[arg(long, value_enum, default_value_t = ExportFormat::Jsonl)]
        format: ExportFormat,
        /// The new file. An existing one is not overwritten.
        #[arg(long, value_name = "FILE")]
        output: PathBuf,
    },
    /// Send every entry to a log system as well.
    #[command(subcommand)]
    Forward(ForwardCommand),
}

#[derive(Debug, clap::Subcommand)]
enum ForwardCommand {
    /// Show where the log is sent and what is still waiting.
    Status,
    /// Add a target: tcp://host:601, tls://host:6514 or https://…
    Add {
        /// The address, or `-` to read it from the first line of stdin. Use
        /// `-` for a webhook address that contains a token.
        address: String,
        /// Read a webhook's token from the next line of stdin.
        #[arg(long)]
        token_stdin: bool,
        #[arg(long, value_enum, default_value_t = Webhook::Jsonl)]
        format: Webhook,
        /// PEM file of the authority that signed a tls:// collector.
        #[arg(long, value_name = "FILE")]
        ca_file: Option<PathBuf>,
        /// Add it. Without this the plan is only shown.
        #[arg(long)]
        yes: bool,
    },
    /// Stop sending to a target.
    Remove {
        id: Uuid,
        /// Remove it. Without this the plan is only shown.
        #[arg(long)]
        yes: bool,
    },
    /// Send everything that is waiting now.
    Push,
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
enum ExportFormat {
    Jsonl,
    Csv,
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
enum Webhook {
    /// One JSON entry per line.
    Jsonl,
    /// Splunk HTTP Event Collector.
    Splunk,
}

#[derive(Debug, clap::Args)]
struct FilterArgs {
    /// query, export, unmask, agent_call, approval, refusal or delivery.
    #[arg(long)]
    action: Option<AuditAction>,
    /// From this date or UTC time.
    #[arg(long, value_name = "WHEN")]
    since: Option<String>,
    /// Up to this date (included) or UTC time.
    #[arg(long, value_name = "WHEN")]
    until: Option<String>,
    /// Text in any field.
    #[arg(long, default_value = "")]
    text: String,
}

impl FilterArgs {
    fn read(self) -> Result<Filter, CliError> {
        let moment = |text: Option<String>, end| {
            text.map(|text| parse_moment(&text, end))
                .transpose()
                .map_err(CliError::usage)
        };
        Ok(Filter {
            action: self.action,
            since: moment(self.since, false)?,
            until: moment(self.until, true)?,
            text: self.text,
        })
    }
}

fn log_error(error: AuditError) -> CliError {
    CliError::io(error.to_string())
}

fn forward_error(error: ForwardError) -> CliError {
    match error {
        ForwardError::BadAddress(why) => CliError::usage(why),
        other => CliError::io(other.to_string()),
    }
}

pub async fn run(args: Args, json: bool) -> ExitCode {
    let own = args.dir.is_none();
    let trail = args.dir.map_or_else(Trail::default_location, Trail::new);
    // A mistyped folder must not pass as an intact, empty log.
    if !own && !trail.dir().is_dir() {
        let missing = format!("there is no folder {}", trail.dir().display());
        return emit(json, None, Err(CliError::usage(missing)));
    }
    let result = match args.command {
        Command::Verify { head } => return check(&trail, head.as_ref(), json),
        Command::Head => {
            let found = head(&trail);
            // Apart from the head, which scripts pass on to `--head` as it is.
            if let (false, Ok((_, data))) = (json, &found) {
                eprintln!("{}", size_line(data));
            }
            found
        }
        Command::List { filter, limit } => list(&trail, filter, limit),
        Command::Export {
            filter,
            format,
            output,
        } => copy_out(&trail, filter, format, output),
        Command::Forward(_) if !own => Err(CliError::usage(
            "only this computer's own log is sent on; leave out --dir",
        )),
        Command::Forward(ForwardCommand::Push) => return push(&trail, json).await,
        Command::Forward(command) => targets(&trail, command),
    };
    match result {
        Ok((text, data)) => emit(json, Some(text), Ok(data)),
        Err(error) => emit(json, None, Err(error)),
    }
}

type Output = Result<(String, Value), CliError>;

fn check(trail: &Trail, anchor: Option<&Anchor>, json: bool) -> ExitCode {
    let found = match verify::verify(trail, anchor) {
        Ok(found) => found,
        Err(error) => return emit(json, None, Err(log_error(error))),
    };
    let problems: Vec<String> = found.problems.iter().map(ToString::to_string).collect();
    let last = found.last.as_ref().map(ToString::to_string);
    let data = json!({
        "intact": found.is_intact(),
        "files": found.files,
        "entries": found.entries,
        "head": last,
        "head_checked": found.anchored,
        "problems": problems,
        "more_problems": found.more_problems,
        "crashed_writes": found.crashed_writes,
        "unknown_entries": found.unknown_entries,
    });
    let mut text = format!(
        "{} {} in {} {}",
        found.entries,
        if found.entries == 1 {
            "entry"
        } else {
            "entries"
        },
        found.files,
        if found.files == 1 { "file" } else { "files" }
    );
    if let Some(last) = &last {
        text.push_str(&format!("\nhead {last}"));
    }
    if found.crashed_writes > 0 {
        text.push_str(&format!(
            "\n{} unfinished {} from a crash; none was reported as recorded",
            found.crashed_writes,
            if found.crashed_writes == 1 {
                "line"
            } else {
                "lines"
            }
        ));
    }
    if found.unknown_entries > 0 {
        text.push_str(&format!(
            "\n{} from a newer version; the chain was checked",
            if found.unknown_entries == 1 {
                "1 entry is".to_owned()
            } else {
                format!("{} entries are", found.unknown_entries)
            }
        ));
    }
    if found.is_intact() {
        text.push_str(if found.anchored {
            "\nThe chain is intact and contains the head you gave."
        } else {
            "\nThe chain is intact. That does not rule out that all of it was rewritten; \
             compare with a head kept elsewhere (--head)."
        });
        return emit(json, Some(text), Ok(data));
    }
    for problem in &problems {
        text.push_str(&format!("\n{problem}"));
    }
    if found.more_problems > 0 {
        text.push_str(&format!("\nand {} more", found.more_problems));
    }
    let mut error = CliError::io("the audit log was changed outside SQLly");
    error.exit = ExitCode::AssertionFailed;
    error.body.code = "audit_log_changed";
    emit_incomplete(json, &text, data, error)
}

fn head(trail: &Trail) -> Output {
    let head = trail.read_head().map_err(log_error)?;
    let head = head.filter(|h| h.seq > 0).ok_or_else(|| {
        CliError::not_found("the log has no head yet; run `audit verify` if it has entries")
    })?;
    let anchor = Anchor {
        seq: head.seq,
        hash: head.hash,
    };
    Ok((
        anchor.to_string(),
        json!({
            "seq": anchor.seq,
            "hash": anchor.hash,
            "size_bytes": trail.size_bytes().map_err(log_error)?,
        }),
    ))
}

fn size_line(head: &Value) -> String {
    let bytes = head["size_bytes"].as_u64().unwrap_or_default();
    format!("log size: {}", crate::agent::query::format_bytes(bytes))
}

fn list(trail: &Trail, filter: FilterArgs, limit: usize) -> Output {
    let page = export::newest(trail, &filter.read()?, limit.clamp(1, 10_000)).map_err(log_error)?;
    let mut lines: Vec<String> = page
        .entries
        .iter()
        .map(|sealed| {
            let e = &sealed.entry;
            let parts = [
                Some(sealed.seq.to_string()),
                Some(e.at.format("%Y-%m-%dT%H:%M:%SZ").to_string()),
                Some(e.action.id().to_string()),
                Some(e.actor.clone()),
                e.connection_name.clone(),
                e.subject.clone(),
                e.rows.map(|rows| format!("{rows} rows")),
                e.reason.as_ref().map(|reason| format!("reason: {reason}")),
                e.sql_redacted.clone(),
            ];
            let line = parts.into_iter().flatten().collect::<Vec<_>>().join("  ");
            // One entry, one line, and nothing that drives the terminal.
            line.replace(char::is_control, " ")
        })
        .collect();
    if lines.is_empty() {
        lines.push("no entries".into());
    }
    if page.more {
        lines.push("older entries were left out; raise --limit".into());
    }
    if page.unreadable > 0 {
        lines.push(format!(
            "{} lines cannot be read; run `audit verify`",
            page.unreadable
        ));
    }
    Ok((
        lines.join("\n"),
        json!({
            "entries": page.entries,
            "more": page.more,
            "unreadable": page.unreadable,
        }),
    ))
}

fn copy_out(trail: &Trail, filter: FilterArgs, format: ExportFormat, output: PathBuf) -> Output {
    let filter = filter.read()?;
    let format = match format {
        ExportFormat::Jsonl => Format::JsonLines,
        ExportFormat::Csv => Format::Csv,
    };
    let failed = |e: std::io::Error| CliError::io(format!("{}: {e}", output.display()));
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&output)
        .map_err(failed)?;
    let mut writer = BufWriter::new(file);
    let done = export::export(trail, &filter, format, &mut writer).map_err(log_error)?;
    writer.flush().map_err(failed)?;
    // In this computer's log, also when a copy was read.
    sqlly_services::audit_trail::record(
        AuditEntry::new(AuditAction::Export)
            .subject(format!("Audit log to {}", output.display()))
            .rows(done.entries),
    )
    .map_err(log_error)?;
    let mut text = format!("{} entries written to {}", done.entries, output.display());
    if done.unreadable > 0 {
        text.push_str(&format!(
            "\n{} lines cannot be read and were left out; run `audit verify`",
            done.unreadable
        ));
    }
    Ok((
        text,
        json!({
            "output": output,
            "entries": done.entries,
            "unreadable": done.unreadable,
        }),
    ))
}

fn stdin_line() -> Result<String, CliError> {
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut line)
        .map_err(|e| CliError::io(e.to_string()))?;
    let line = line.trim().to_string();
    if line.is_empty() {
        return Err(CliError::usage("stdin has no more lines"));
    }
    Ok(line)
}

fn targets(trail: &Trail, command: ForwardCommand) -> Output {
    match command {
        ForwardCommand::Add {
            address,
            token_stdin,
            format,
            ca_file,
            yes,
        } => {
            let address = if address == "-" {
                stdin_line()?
            } else {
                address
            };
            let token = token_stdin.then(stdin_line).transpose()?;
            let format = match format {
                Webhook::Jsonl => WebhookFormat::JsonLines,
                Webhook::Splunk => WebhookFormat::SplunkHec,
            };
            let (kind, secret) =
                forward::parse_address(&address, ca_file, format, token).map_err(forward_error)?;
            if token_stdin && secret.is_none() {
                return Err(CliError::usage("only a webhook takes a token"));
            }
            if !yes {
                let preview = forward::Target {
                    id: Uuid::nil(),
                    kind,
                };
                return Ok((
                    format!(
                        "Would send the whole audit log, and every new entry, to {}.\nNothing was changed. Add --yes to do it.",
                        preview.label()
                    ),
                    json!({ "changed": false, "target": preview.label() }),
                ));
            }
            let target = forward::add_target(trail, &KeyringSecrets, kind, secret.as_ref())
                .map_err(forward_error)?;
            Ok((
                format!(
                    "added {} {}\nSQLly sends while the app is open; `audit forward push` sends now",
                    target.id,
                    target.label()
                ),
                json!({ "changed": true, "id": target.id, "target": target.label() }),
            ))
        }
        ForwardCommand::Remove { id, yes } => {
            let target = forward::load_targets(trail)
                .map_err(log_error)?
                .into_iter()
                .find(|t| t.id == id)
                .ok_or_else(|| CliError::not_found(format!("there is no target {id}")))?;
            let label = target.label();
            if !yes {
                return Ok((
                    format!(
                        "Would stop sending the audit log to {label}.\nNothing was changed. Add --yes to do it."
                    ),
                    json!({ "changed": false, "target": label }),
                ));
            }
            forward::remove_target(trail, &KeyringSecrets, id).map_err(forward_error)?;
            Ok((
                format!("removed {label}"),
                json!({ "changed": true, "target": label }),
            ))
        }
        ForwardCommand::Status | ForwardCommand::Push => status(trail),
    }
}

fn status(trail: &Trail) -> Output {
    let newest = trail
        .read_head()
        .map_err(log_error)?
        .map_or(0, |head| head.seq);
    let mut lines = Vec::new();
    let mut data = Vec::new();
    for target in forward::load_targets(trail).map_err(log_error)? {
        let state = forward::status(trail, target.id);
        let waiting = newest.saturating_sub(state.sent_up_to());
        let mut line = format!("{}  {}  {waiting} waiting", target.id, target.label());
        if let Some(at) = state.last_sent {
            line.push_str(&format!("  last sent {}", at.format("%Y-%m-%dT%H:%M:%SZ")));
        }
        if let Some(error) = &state.last_error {
            line.push_str(&format!("  last attempt failed: {error}"));
        }
        lines.push(line);
        data.push(json!({
            "id": target.id,
            "target": target.label(),
            "waiting": waiting,
            "last_sent": state.last_sent,
            "last_error": state.last_error,
        }));
    }
    if lines.is_empty() {
        lines.push("the audit log is kept on this computer only".into());
    }
    Ok((lines.join("\n"), json!({ "targets": data })))
}

async fn push(trail: &Trail, json: bool) -> ExitCode {
    let targets = match forward::load_targets(trail) {
        Ok(targets) => targets,
        Err(error) => return emit(json, None, Err(log_error(error))),
    };
    if targets.is_empty() {
        let none = "there is no target; add one with `audit forward add`";
        return emit(json, None, Err(CliError::usage(none)));
    }
    let secrets: Arc<dyn SecretStore> = Arc::new(KeyringSecrets);
    let mut failed = 0;
    let mut lines = Vec::new();
    let mut data = Vec::new();
    for target in &targets {
        let result = forward::push(trail, target, Arc::clone(&secrets)).await;
        let error = result.as_ref().err().map(ToString::to_string);
        lines.push(match &result {
            Ok(sent) => format!("{}  {sent} sent", target.label()),
            Err(error) => {
                failed += 1;
                format!("{}  {error}", target.label())
            }
        });
        data.push(json!({
            "id": target.id,
            "target": target.label(),
            "sent": result.ok(),
            "error": error,
        }));
    }
    let (text, data) = (lines.join("\n"), json!({ "targets": data }));
    if failed == 0 {
        return emit(json, Some(text), Ok(data));
    }
    let error = CliError::io(format!(
        "{failed} of {} targets did not get everything; it stays queued",
        targets.len()
    ));
    emit_incomplete(json, &text, data, error)
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;

    use super::*;

    #[derive(clap::Parser)]
    struct Cli {
        #[command(flatten)]
        args: Args,
    }

    fn parse(line: &str) -> Result<Args, clap::Error> {
        Cli::try_parse_from(line.split_whitespace()).map(|cli| cli.args)
    }

    async fn exit(line: &str) -> ExitCode {
        run(parse(line).unwrap(), true).await
    }

    #[test]
    fn bad_values_are_usage_errors() {
        assert!(parse("audit verify --head 12:zz").is_err());
        assert!(parse("audit list --action drop").is_err());
        assert!(parse("audit list --action agent-call --since 2026-12-01").is_ok());
        assert!(parse("audit export").is_err());
    }

    #[test]
    fn an_edited_log_fails_verification() {
        let dir = tempfile::tempdir().unwrap();
        let trail = Trail::new(dir.path());
        for name in ["one.csv", "two.csv"] {
            trail
                .append(AuditEntry::new(AuditAction::Export).subject(name))
                .unwrap();
        }
        let verify = |t: &Trail| check(t, None, true);
        assert_eq!(verify(&trail), ExitCode::Ok);
        let path = dir.path().join("trail-000001.jsonl");
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, text.replace("one.csv", "1.csv")).unwrap();
        assert_eq!(verify(&trail), ExitCode::AssertionFailed);
    }

    #[test]
    fn the_head_comes_with_the_size_of_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let trail = Trail::new(dir.path());
        trail
            .append(AuditEntry::new(AuditAction::Export).subject("one.csv"))
            .unwrap();
        let (text, data) = head(&trail).unwrap();
        assert!(text.parse::<Anchor>().is_ok(), "{text}");
        let file = std::fs::metadata(dir.path().join("trail-000001.jsonl")).unwrap();
        assert_eq!(data["size_bytes"], file.len());
        assert!(size_line(&data).starts_with("log size: "));
    }

    #[tokio::test]
    async fn a_missing_folder_is_not_an_intact_log() {
        assert_eq!(
            exit("audit verify --dir /no/such/folder").await,
            ExitCode::Usage
        );
    }

    #[test]
    fn adding_a_target_needs_yes() {
        let dir = tempfile::tempdir().unwrap();
        let trail = Trail::new(dir.path());
        let Command::Forward(command) = parse("audit forward add tls://siem.example.com")
            .unwrap()
            .command
        else {
            panic!("not a forward command");
        };
        let (_, data) = targets(&trail, command).unwrap();
        assert_eq!(data["changed"], false);
        assert!(forward::load_targets(&trail).unwrap().is_empty());
    }
}
