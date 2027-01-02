//! `sqlly-cli boards`: list, read, export, send and share result boards.
//!
//! Reads run on the board's saved connection, read-only, and never on
//! anything but a SELECT. `digest` sends, so it shows its plan and needs
//! `--yes`; a schedule runs that same command line.

use std::collections::{BTreeMap, HashMap};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::Utc;
use serde_json::{Value, json};
use sqlly_core::ConnectionProfile;
use sqlly_core::release::{Feature, is_released};
use sqlly_services::Services;
use sqlly_services::audit_trail::{self, AuditAction, AuditEntry};
use sqlly_services::boards::present::{self, Snapshot, digest};
use sqlly_services::boards::run::{
    Masking, Production, ROW_CAP, Reader, Reading, TileState, figure, tile_key,
};
use sqlly_services::boards::{
    Board, BoardError, BoardStore, Digest, DigestFormat, TileView, params, share,
};
use sqlly_services::delivery::{Channel, DeliveryError, deliver};
use sqlly_services::masking::MaskingRules;
use sqlly_services::mcp::rules::FileRules;
use sqlly_services::notebook::params::{ResolvedParams, SystemClock};
use sqlly_services::publish::build::mask_formats;
use sqlly_services::report::{self, RenderOptions, ReportFormat};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::agent::connections::{self, load_store, resolve_connection, store_path};
use crate::agent::{CliError, ExitCode, emit, emit_incomplete};

/// Largest request the team server may write.
const MAX_REQUEST_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, clap::Subcommand)]
enum Action {
    /// List the boards on this computer.
    List {
        /// Only boards of this connection (name or id).
        #[arg(long)]
        connection: Option<String>,
    },
    /// Show a board's tiles and filters without reading anything.
    Show {
        #[command(flatten)]
        board: Which,
    },
    /// Read every tile and print its figures.
    Refresh {
        #[command(flatten)]
        board: Which,
        #[command(flatten)]
        filters: Filters,
    },
    /// Read every tile and write the board to a file. Masked columns stay
    /// masked.
    Export {
        #[command(flatten)]
        board: Which,
        #[command(flatten)]
        filters: Filters,
        #[arg(long, value_enum, default_value_t = FileFormat::Pdf)]
        format: FileFormat,
        /// File to write, or a folder for png, which gives one file per chart.
        #[arg(long)]
        out: PathBuf,
        /// Replace files that are already there.
        #[arg(long)]
        force: bool,
    },
    /// Read the board once and send it by email, Slack or Teams.
    #[command(hide = !is_released(Feature::Jobs))]
    Digest(Box<DigestArgs>),
    /// Print the board for a team server. It holds the SQL and no connection
    /// details.
    #[command(hide = !is_released(Feature::TeamBoards))]
    Share {
        #[command(flatten)]
        board: Which,
        /// Whether visitors may read new data. The default is yes, and no for
        /// a cloud warehouse.
        #[arg(long)]
        visitors_may_read: Option<bool>,
    },
    /// Answer one request of a team server on standard input.
    #[command(hide = true)]
    RenderShare,
}

#[derive(Debug, clap::Args)]
struct Which {
    /// The board's name or id.
    board: String,
    /// Its connection, when two connections have a board of this name.
    #[arg(long)]
    connection: Option<String>,
}

#[derive(Debug, clap::Args)]
struct Filters {
    /// A filter value, as name=value. Repeat for more. Others keep their
    /// default.
    #[arg(long = "param", value_name = "NAME=VALUE")]
    params: Vec<String>,
}

#[derive(Debug, clap::Args)]
struct DigestArgs {
    #[command(flatten)]
    board: Which,
    #[command(flatten)]
    filters: Filters,
    /// Send to Slack through this credential entry, instead of the channel
    /// saved with the board.
    #[arg(long, value_name = "CREDENTIAL", conflicts_with_all = ["teams", "email"])]
    slack: Option<String>,
    /// Send to Teams through this credential entry.
    #[arg(long, value_name = "CREDENTIAL", conflicts_with = "email")]
    teams: Option<String>,
    /// Send by email through this credential entry. Needs --to.
    #[arg(long, value_name = "CREDENTIAL", requires = "to")]
    email: Option<String>,
    /// An address the email goes to. Repeat for more.
    #[arg(long, requires = "email")]
    to: Vec<String>,
    #[arg(long, value_enum)]
    attach: Option<Attach>,
    /// Send. Without it the plan is printed and nothing is read or sent.
    #[arg(long)]
    yes: bool,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum FileFormat {
    Html,
    Pdf,
    Png,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum Attach {
    Pdf,
    Images,
}

impl Action {
    /// Sending needs a secret that is saved with Jobs, and a copied board
    /// needs the Boards page of a team server.
    fn is_released(&self) -> bool {
        match self {
            Self::Digest(_) => is_released(Feature::Jobs),
            Self::Share { .. } | Self::RenderShare => is_released(Feature::TeamBoards),
            _ => true,
        }
    }
}

pub async fn run(args: Args, json: bool) -> ExitCode {
    if !args.action.is_released() {
        return super::not_yet();
    }
    match args.action {
        Action::List { connection } => {
            let result = list(connection.as_deref());
            let text = result.as_ref().ok().map(list_text);
            emit(json, text, result)
        }
        Action::Show { board } => {
            let result = find(&board).map(|board| describe(&board));
            let text = result.as_ref().ok().map(pretty);
            emit(json, text, result)
        }
        Action::Refresh { board, filters } => refresh(&board, &filters, json).await,
        Action::Export {
            board,
            filters,
            format,
            out,
            force,
        } => export(&board, &filters, format, &out, force, json).await,
        Action::Digest(args) => send(&args, json).await,
        Action::Share {
            board,
            visitors_may_read,
        } => {
            let result = shared(&board, visitors_may_read);
            let text = result.as_ref().ok().map(pretty);
            emit(json, text, result)
        }
        Action::RenderShare => render_share().await,
    }
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_default()
}

fn hinted(mut error: CliError, hint: &str) -> CliError {
    error.body.hint = Some(hint.to_string());
    error
}

fn board_error(error: BoardError) -> CliError {
    match &error {
        BoardError::NoBoard(_) | BoardError::NoTile => hinted(
            CliError::not_found(error.to_string()),
            "run: sqlly-cli boards list",
        ),
        BoardError::Ambiguous(_) => hinted(
            CliError::usage(error.to_string()),
            "pass --connection, or the board's id",
        ),
        BoardError::NotARead(_) => CliError::policy(error.to_string(), None),
        BoardError::Newer | BoardError::Unreadable(_) | BoardError::Unsaved(_) => {
            CliError::io(error.to_string())
        }
        _ => CliError::usage(error.to_string()),
    }
}

fn connection_id(name: &str) -> Result<Uuid, CliError> {
    Ok(resolve_connection(&load_store(&store_path())?, name)?.id.0)
}

fn find(which: &Which) -> Result<Board, CliError> {
    let connection = which.connection.as_deref().map(connection_id).transpose()?;
    BoardStore::default_location()
        .find(&which.board, connection)
        .map_err(board_error)
}

fn list(connection: Option<&str>) -> Result<Value, CliError> {
    let connection = connection.map(connection_id).transpose()?;
    let boards: Vec<Value> = BoardStore::default_location()
        .list()
        .map_err(board_error)?
        .iter()
        .filter(|b| connection.is_none_or(|c| b.connection_id == Some(c)))
        .map(|b| {
            json!({
                "id": b.id,
                "name": b.name,
                "connection": b.connection_name,
                "tiles": b.tiles.len(),
                "updated_at": b.updated_at,
            })
        })
        .collect();
    Ok(json!({ "boards": boards }))
}

fn list_text(value: &Value) -> String {
    let boards = value["boards"].as_array().map_or(&[][..], Vec::as_slice);
    if boards.is_empty() {
        return "no boards".to_string();
    }
    boards
        .iter()
        .map(|b| {
            format!(
                "{}  {}  ({}, {} tiles)",
                b["id"].as_str().unwrap_or_default(),
                b["name"].as_str().unwrap_or_default(),
                b["connection"].as_str().unwrap_or_default(),
                b["tiles"],
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn describe(board: &Board) -> Value {
    json!({
        "id": board.id,
        "name": board.name,
        "connection": board.connection_name,
        "filters": board.parameters,
        "digest": board.digest,
        "tiles": board.tiles.iter().map(|t| json!({
            "id": t.id,
            "title": t.title,
            "database": t.database,
            "sql": t.sql,
            "view": t.view,
            "refresh_secs": t.refresh_secs,
            "last_read_at": t.last_read_at,
        })).collect::<Vec<_>>(),
    })
}

fn typed(filters: &Filters) -> Result<BTreeMap<String, String>, CliError> {
    filters
        .params
        .iter()
        .map(|pair| {
            pair.split_once('=')
                .map(|(name, value)| (name.trim().to_string(), value.to_string()))
                .ok_or_else(|| CliError::usage(format!("--param {pair}: write it as name=value")))
        })
        .collect()
}

/// The values of the board's filters. A wrong or missing one stops the
/// command before anything is read.
fn values(board: &Board, filters: &Filters) -> Result<ResolvedParams, CliError> {
    let typed = typed(filters)?;
    if let Some(name) = typed.keys().find(|name| {
        !board
            .parameters
            .iter()
            .any(|def| def.name.eq_ignore_ascii_case(name))
    }) {
        return Err(CliError::usage(format!("the board has no filter {name}")));
    }
    let resolved = params::resolve(&board.parameters, &typed, &SystemClock);
    if let Some((name, error)) = resolved.errors.iter().next() {
        return Err(CliError::usage(format!(
            "filter {name}: {}",
            error.message().fallback()
        )));
    }
    Ok(resolved)
}

fn connection_of(board: &Board) -> Result<ConnectionProfile, CliError> {
    let store = load_store(&store_path())?;
    let id = board.connection_id.ok_or_else(|| {
        CliError::not_found("the board has no connection; pin its results again from one")
    })?;
    resolve_connection(&store, &id.to_string()).map_err(|_| {
        CliError::not_found(format!(
            "the board's connection {} is no longer saved",
            board.connection_name
        ))
    })
}

/// As the app sees it: production itself, or handed down by its client,
/// project or environment.
fn is_production(profile: &ConnectionProfile) -> Result<bool, CliError> {
    let store = load_store(&store_path())?;
    Ok(connections::is_production(&store, profile)
        || connections::inherited_safety(&store, profile).0)
}

/// A board that was read.
struct Done {
    board: Arc<Board>,
    profile: ConnectionProfile,
    values: ResolvedParams,
    states: HashMap<Uuid, TileState>,
    keys: HashMap<Uuid, String>,
}

impl Done {
    fn snapshot(&self) -> Snapshot<'_> {
        Snapshot {
            board: &self.board,
            states: &self.states,
            keys: &self.keys,
            values: &self.values,
            now: Utc::now(),
        }
    }

    /// Why each failed tile failed, for the person who runs the command.
    fn failures(&self) -> Vec<String> {
        self.board
            .tiles
            .iter()
            .filter_map(|tile| {
                let (error, _) = self.states.get(&tile.id)?.failure.as_ref()?;
                Some(format!("{}: {}", tile.title, error.message().fallback()))
            })
            .collect()
    }
}

/// What the app masks for this person. A settings file that cannot be read
/// stops the command: it may mask more than the defaults do.
fn masking(reader: Reader) -> Result<Masking, CliError> {
    let folder = dirs::data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("SQLLY");
    Ok(Masking {
        rules: FileRules::readable_masking()
            .ok_or_else(|| CliError::io("cannot read the masking rules of the app"))?,
        reader,
        also: None,
        formats: masked_formats(&folder.join("result-formatting.json"))?,
    })
}

/// The columns with a Mask format in the app's Settings, kept in `file`.
fn masked_formats(file: &Path) -> Result<Vec<String>, CliError> {
    let failed = |why: String| CliError::io(format!("cannot read the column formats: {why}"));
    match std::fs::read_to_string(file) {
        Ok(text) => mask_formats(&text).map_err(failed),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(failed(e.to_string())),
    }
}

async fn read(board: Board, filters: &Filters, reader: Reader) -> Result<Done, CliError> {
    let values = values(&board, filters)?;
    let profile = connection_of(&board)?;
    let cancel = CancellationToken::new();
    let signal = cancel.clone();
    let watch = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            signal.cancel();
        }
    });
    let board = Arc::new(board);
    let reading = Reading {
        executor: Services::new().queries,
        profile: profile.clone(),
        board: Arc::clone(&board),
        values: values.clone(),
        masking: masking(reader)?,
        row_cap: ROW_CAP,
        production: Some(Production::of(is_production(&profile)?)),
        cancel: cancel.clone(),
    };
    let results = reading.all().await;
    watch.abort();
    if cancel.is_cancelled() {
        return Err(CliError::cancelled("stopped; nothing was written or sent"));
    }
    let mut states: HashMap<Uuid, TileState> = HashMap::new();
    let mut reads = Vec::new();
    for (id, result) in results {
        if let Ok(data) = &result {
            reads.push((id, data.read_at));
        }
        states.entry(id).or_default().take(result, Utc::now());
    }
    // Only a note for the app's list; the data is here either way.
    if let Err(error) = BoardStore::default_location().note_reads(board.id, &reads) {
        eprintln!("warning: {error}");
    }
    let keys = board
        .tiles
        .iter()
        .filter_map(|t| Some((t.id, tile_key(t, &profile, &board, &values).ok()?)))
        .collect();
    Ok(Done {
        board,
        profile,
        values,
        states,
        keys,
    })
}

async fn refresh(which: &Which, filters: &Filters, json: bool) -> ExitCode {
    let done = match find(which) {
        Ok(board) => read(board, filters, Reader::Here).await,
        Err(error) => Err(error),
    };
    let done = match done {
        Ok(done) => done,
        Err(error) => return emit(json, None, Err(error)),
    };
    let tiles: Vec<Value> = done
        .board
        .tiles
        .iter()
        .map(|t| tile_json(&done, t))
        .collect();
    let text = tiles
        .iter()
        .map(|t| {
            format!(
                "{}: {}  {}",
                t["title"].as_str().unwrap_or_default(),
                t["value"].as_str().unwrap_or("-"),
                t["notes"]
                    .as_array()
                    .map(|n| n
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(" "))
                    .unwrap_or_default(),
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let data = json!({ "board": done.board.name, "tiles": tiles });
    finish(json, text, data, &done)
}

/// Success only when every tile was read.
fn finish(json: bool, text: String, data: Value, done: &Done) -> ExitCode {
    let failures = done.failures();
    if failures.is_empty() {
        return emit(json, Some(text), Ok(data));
    }
    let error = CliError::sql(format!(
        "{} of {} tiles could not be read: {}",
        failures.len(),
        done.board.tiles.len(),
        failures.join("; ")
    ));
    emit_incomplete(json, &text, data, error)
}

fn tile_json(done: &Done, tile: &sqlly_services::boards::Tile) -> Value {
    let state = done.states.get(&tile.id).cloned().unwrap_or_default();
    let key = done.keys.get(&tile.id).map(String::as_str);
    let standing = state.standing(key, tile.refresh_secs, Utc::now());
    let data = state.data.as_deref();
    let value = data.map(|data| match &tile.view {
        TileView::Figure {
            column,
            aggregate,
            format,
        } => present::figure_text(&figure(data, column.as_deref(), *aggregate), format)
            .unwrap_or_else(|words| words.fallback().to_string()),
        _ => format!("{} rows", data.table.rows.len()),
    });
    json!({
        "id": tile.id,
        "title": tile.title,
        "value": value,
        "rows": data.map(|d| d.table.rows.len()),
        "read_at": standing.read_at,
        "failed": standing.failed,
        "truncated": standing.truncated_at.is_some(),
        "notes": present::notes(standing, data)
            .iter()
            .map(|n| n.fallback().to_string())
            .collect::<Vec<_>>(),
    })
}

/// Write the audit entry before the thing happens. No entry, no action.
async fn audited(entry: AuditEntry) -> Result<(), CliError> {
    tokio::task::spawn_blocking(move || audit_trail::record(entry))
        .await
        .map_err(|e| CliError::internal(e.to_string()))?
        .map_err(|e| CliError::io(format!("stopped, because the audit trail failed: {e}")))
}

async fn export(
    which: &Which,
    filters: &Filters,
    format: FileFormat,
    out: &Path,
    force: bool,
    json: bool,
) -> ExitCode {
    let done = match find(which) {
        Ok(board) => read(board, filters, Reader::Elsewhere).await,
        Err(error) => Err(error),
    };
    let done = match done {
        Ok(done) => done,
        Err(error) => return emit(json, None, Err(error)),
    };
    match write_files(&done, format, out, force).await {
        Ok(files) => {
            let text = files.join("\n");
            let data = json!({ "board": done.board.name, "files": files });
            finish(json, text, data, &done)
        }
        Err(error) => emit(json, None, Err(error)),
    }
}

async fn write_files(
    done: &Done,
    format: FileFormat,
    out: &Path,
    force: bool,
) -> Result<Vec<String>, CliError> {
    let options = RenderOptions::default();
    let doc = present::report(&done.snapshot(), report::english);
    let format = match format {
        FileFormat::Html => ReportFormat::Html,
        FileFormat::Pdf => ReportFormat::Pdf,
        FileFormat::Png => ReportFormat::Png,
    };
    let rendered = report::render(&doc, format, &options)
        .map_err(|e| CliError::usage(e.message().fallback().to_string()))?;
    let targets: Vec<PathBuf> = if format == ReportFormat::Png {
        rendered.files.iter().map(|f| out.join(&f.path)).collect()
    } else {
        vec![out.to_path_buf()]
    };
    if !force && let Some(there) = targets.iter().find(|p| p.exists()) {
        return Err(hinted(
            CliError::usage(format!("{} is already there", there.display())),
            "pass --force to replace it",
        ));
    }
    let rows: usize = done
        .states
        .values()
        .filter_map(|s| s.data.as_ref())
        .map(|d| d.table.rows.len())
        .sum();
    audited(
        AuditEntry::new(AuditAction::Export)
            .on(&done.profile)
            .rows(rows as u64)
            .subject(format!("board {} to {}", done.board.name, out.display())),
    )
    .await?;
    let io = |path: &Path, e: std::io::Error| CliError::io(format!("{}: {e}", path.display()));
    for (file, target) in rendered.files.iter().zip(&targets) {
        if let Some(folder) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(folder).map_err(|e| io(folder, e))?;
        }
        // A write that fails halfway must not cost the earlier file.
        replace_file(target, &file.bytes).map_err(|e| io(target, e))?;
    }
    Ok(targets.iter().map(|p| p.display().to_string()).collect())
}

fn replace_file(target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let folder = target.parent().filter(|p| !p.as_os_str().is_empty());
    let mut temp = tempfile::NamedTempFile::new_in(folder.unwrap_or(Path::new(".")))?;
    std::io::Write::write_all(&mut temp, bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(target).map(|_| ()).map_err(|e| e.error)
}

/// Where the digest goes: the flags, else what the board has.
fn destination(args: &DigestArgs, board: &Board) -> Result<Digest, CliError> {
    let channel = match (&args.slack, &args.teams, &args.email) {
        (Some(secret), _, _) => Some(Channel::Slack {
            secret: secret.clone(),
        }),
        (_, Some(secret), _) => Some(Channel::Teams {
            secret: secret.clone(),
        }),
        (_, _, Some(secret)) => Some(Channel::Email {
            secret: secret.clone(),
            to: args.to.clone(),
        }),
        (None, None, None) => None,
    };
    let saved = board.digest.clone();
    let format = match args.attach {
        Some(Attach::Pdf) => DigestFormat::Pdf,
        Some(Attach::Images) => DigestFormat::Images,
        None => saved.as_ref().map(|d| d.format).unwrap_or_default(),
    };
    channel
        .or_else(|| saved.map(|d| d.channel))
        .map(|channel| Digest { channel, format })
        .ok_or_else(|| {
            hinted(
                CliError::usage("the board has no digest channel"),
                "pass --slack, --teams or --email, or set it on the board in the app",
            )
        })
}

/// The channel in words. Credential entries are names, never the secret.
fn channel_text(channel: &Channel) -> String {
    match channel {
        Channel::Slack { secret } => format!("Slack ({secret})"),
        Channel::Teams { secret } => format!("Teams ({secret})"),
        Channel::Webhook { secret } => format!("webhook ({secret})"),
        Channel::Email { secret, to } => format!("email to {} ({secret})", to.join(", ")),
    }
}

async fn send(args: &DigestArgs, json: bool) -> ExitCode {
    let planned = find(&args.board).and_then(|board| {
        values(&board, &args.filters)?;
        connection_of(&board)?;
        let digest = destination(args, &board)?;
        Ok((board, digest))
    });
    let (board, target) = match planned {
        Ok(planned) => planned,
        Err(error) => return emit(json, None, Err(error)),
    };
    let to = channel_text(&target.channel);
    if !args.yes {
        let text = format!(
            "would read {} tiles of {} on {} and send them to {to}\nnothing was read or sent; add --yes to send",
            board.tiles.len(),
            board.name,
            board.connection_name,
        );
        let data = json!({
            "sent": false,
            "board": board.name,
            "tiles": board.tiles.len(),
            "to": to,
            "format": target.format,
        });
        return emit(json, Some(text), Ok(data));
    }
    let done = match read(board, &args.filters, Reader::Elsewhere).await {
        Ok(done) => done,
        Err(error) => return emit(json, None, Err(error)),
    };
    let sent = async {
        let options = RenderOptions::default();
        let message = digest(&done.snapshot(), target.format, &options)
            .map_err(|e| CliError::internal(e.message().fallback().to_string()))?;
        audited(
            AuditEntry::new(AuditAction::Delivery)
                .on(&done.profile)
                .subject(format!("board {} to {to}", done.board.name)),
        )
        .await?;
        deliver(&target.channel, &message)
            .await
            .map_err(|error| match error {
                DeliveryError::Unknown(_) => CliError::connection(format!(
                    "{error}; sending again may make a second message"
                )),
                other => CliError::connection(other.to_string()),
            })
    }
    .await;
    match sent {
        Ok(()) => {
            let data = json!({ "sent": true, "board": done.board.name, "to": to });
            finish(
                json,
                format!("sent {} to {to}", done.board.name),
                data,
                &done,
            )
        }
        Err(error) => emit(json, None, Err(error)),
    }
}

fn shared(which: &Which, visitors_may_read: Option<bool>) -> Result<Value, CliError> {
    let board = find(which)?;
    let profile = connection_of(&board)?;
    let masking = masking(Reader::Elsewhere)?;
    let shared = share::SharedBoard::new(
        &board,
        &profile,
        masking.rules,
        masking.formats,
        visitors_may_read,
    );
    shared.check().map_err(board_error)?;
    audit_trail::record(
        AuditEntry::new(AuditAction::Export)
            .on(&profile)
            .subject(format!("board {} for a team server", board.name)),
    )
    .map_err(|e| CliError::io(format!("stopped, because the audit trail failed: {e}")))?;
    serde_json::to_value(shared).map_err(|e| CliError::internal(e.to_string()))
}

/// One request on standard input, one answer on standard output. The team
/// server names its credential file in the environment, as for an engine, and
/// this process reads no saved connection of the person it runs as.
async fn render_share() -> ExitCode {
    match answer_share().await {
        Ok(text) => {
            println!("{text}");
            ExitCode::Ok
        }
        Err(error) => {
            // For the server's log. The page says only that it failed.
            eprintln!("error: {}", error.body.message);
            error.exit
        }
    }
}

async fn answer_share() -> Result<String, CliError> {
    let path = std::env::var_os("SQLLY_ENGINE_PROXY_CREDENTIALS")
        .ok_or_else(|| CliError::usage("this command is started by a SQLly team server"))?;
    // As for a proxied engine: a visitor must not reach this host's files.
    sqlly_engines::duckdb::set_extension_downloads_allowed(false);
    sqlly_engines::duckdb::set_external_access_allowed(false);
    let text = std::fs::read_to_string(&path).map_err(|e| CliError::io(e.to_string()))?;
    let catalog = sqlly_core::credential_proxy::ProxyCatalog::from_credential_text(&text)
        .map_err(|e| CliError::io(e.to_string()))?;
    let request = tokio::task::spawn_blocking(|| {
        let mut bytes = Vec::new();
        std::io::stdin()
            .take(MAX_REQUEST_BYTES)
            .read_to_end(&mut bytes)
            .map(|_| bytes)
    })
    .await
    .map_err(|e| CliError::internal(e.to_string()))?
    .map_err(|e| CliError::io(e.to_string()))?;
    let request: share::Request =
        serde_json::from_slice(&request).map_err(|e| CliError::usage(e.to_string()))?;
    let profile = catalog
        .profiles
        .iter()
        .find(|p| p.id.0.to_string() == request.connection || p.name == request.connection)
        .cloned()
        .ok_or_else(|| CliError::not_found("the profile no longer has the board's connection"))?;
    let reading = Reading {
        executor: Services::new().queries,
        profile,
        board: Arc::new(Board::new("", None, "")),
        values: ResolvedParams::default(),
        masking: Masking {
            rules: MaskingRules::default(),
            reader: Reader::Elsewhere,
            // Those of the person who shares it are added from the document.
            also: None,
            formats: Vec::new(),
        },
        row_cap: request.max_rows,
        production: None,
        cancel: CancellationToken::new(),
    };
    let answer = share::answer(request, reading, &SystemClock)
        .await
        .map_err(board_error)?;
    serde_json::to_string(&answer).map_err(|e| CliError::internal(e.to_string()))
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;
    use sqlly_core::DatabaseType;
    use sqlly_services::boards::Tile;

    use super::*;

    #[derive(clap::Parser)]
    struct Cli {
        #[command(flatten)]
        args: Args,
    }

    fn digest_args(line: &str) -> Result<DigestArgs, clap::Error> {
        let line = format!("x digest Sales {line}");
        Cli::try_parse_from(line.split_whitespace()).map(|cli| match cli.args.action {
            Action::Digest(args) => *args,
            other => panic!("{other:?}"),
        })
    }

    #[test]
    fn sending_and_sharing_wait_for_the_feature_they_need() {
        for (line, feature) in [
            ("x digest Sales", Feature::Jobs),
            ("x share Sales", Feature::TeamBoards),
        ] {
            let cli = Cli::try_parse_from(line.split_whitespace()).unwrap();
            assert_eq!(cli.args.action.is_released(), is_released(feature));
        }
        let list = Cli::try_parse_from(["x", "list"]).unwrap();
        assert!(list.args.action.is_released());
    }

    fn board() -> Board {
        let engine = DatabaseType::Postgres;
        let mut board = Board::new("Sales", None, "c");
        let view = TileView::Table { rows: 5 };
        let tile = Tile::new("t", "select $region", engine, view).unwrap();
        board.pin(tile, engine).unwrap();
        board
    }

    #[test]
    fn an_export_replaces_the_earlier_file_whole() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sales.html");
        replace_file(&file, b"a longer first export").unwrap();
        replace_file(&file, b"second").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"second");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn mask_formats_are_read_or_the_command_stops() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("result-formatting.json");
        assert!(masked_formats(&file).unwrap().is_empty());
        std::fs::write(&file, r#"{"columnOverrides": {"card": {"kind": "mask"}}}"#).unwrap();
        assert_eq!(masked_formats(&file).unwrap(), ["card"]);
        std::fs::write(&file, "{").unwrap();
        assert!(masked_formats(&file).is_err());
    }

    #[test]
    fn a_digest_is_only_a_plan_without_yes() {
        assert!(!digest_args("--slack team-hook").unwrap().yes);
        assert!(digest_args("--slack a --teams b").is_err());
        assert!(digest_args("--email smtp").is_err(), "nobody to send to");
    }

    #[test]
    fn flags_win_over_the_saved_channel_and_none_is_an_error() {
        let mut board = board();
        let none = digest_args("").unwrap();
        assert!(destination(&none, &board).is_err());
        board.digest = Some(Digest {
            channel: Channel::Slack {
                secret: "saved".into(),
            },
            format: DigestFormat::Images,
        });
        let saved = destination(&none, &board).unwrap();
        assert_eq!(Some(saved), board.digest);
        let args = digest_args("--email smtp --to a@example.com --attach pdf").unwrap();
        let given = destination(&args, &board).unwrap();
        assert_eq!(given.format, DigestFormat::Pdf);
        assert_eq!(
            channel_text(&given.channel),
            "email to a@example.com (smtp)"
        );
    }

    #[test]
    fn a_missing_unknown_or_unreadable_filter_stops_before_reading() {
        let board = board();
        let ask = |params: &[&str]| {
            let params = params.iter().map(|p| p.to_string()).collect();
            values(&board, &Filters { params })
        };
        assert!(ask(&[]).is_err());
        assert!(ask(&["region"]).is_err());
        assert!(ask(&["region=EU", "other=1"]).is_err());
        assert!(ask(&["REGION=a=b"]).is_ok());
    }

    #[test]
    fn a_figure_says_no_value_instead_of_another_rows_number() {
        use sqlly_core::{CellValue, SecretProvider, SecretRef};
        use sqlly_services::analytics::kpi::Aggregate;
        use sqlly_services::boards::run::TileData;
        use sqlly_services::report::doc::{TableBlock, TableColumn};

        let secret = SecretRef {
            provider: SecretProvider::InMemory,
            key: "k".into(),
        };
        let engine = DatabaseType::Postgres;
        for (aggregate, end) in [
            (Aggregate::Last, CellValue::Null),
            (Aggregate::Last, CellValue::String("n/a".into())),
            (Aggregate::Sum, CellValue::String("1,234.50".into())),
        ] {
            let view = TileView::Figure {
                column: Some("total".into()),
                aggregate,
                format: Default::default(),
            };
            let tile = Tile::new("t", "select total from t", engine, view).unwrap();
            let data = TileData {
                table: TableBlock::new(
                    vec![TableColumn::new("total", "numeric")],
                    vec![vec![CellValue::I64(777)], vec![end.clone()]],
                ),
                read_at: Utc::now(),
                key: "k".into(),
                hidden: Vec::new(),
                private: Vec::new(),
            };
            let mut state = TileState::default();
            state.take(Ok(data), Utc::now());
            let done = Done {
                board: Arc::new(board()),
                profile: ConnectionProfile::sql_login("c", "localhost", "u", secret.clone()),
                values: ResolvedParams::default(),
                states: HashMap::from([(tile.id, state)]),
                keys: HashMap::from([(tile.id, "k".to_string())]),
            };
            let shown = tile_json(&done, &tile);
            assert_eq!(shown["value"], "No value", "{aggregate:?} {end:?}");
            assert_eq!(shown["rows"], 2);
        }
    }
}
