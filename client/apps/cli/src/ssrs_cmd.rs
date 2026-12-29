//! `sqlly-cli ssrs`: report servers from scripts and pipelines.
//!
//! Writing commands show their plan and stop. `--write` carries it out, and a
//! production server needs `--confirm-production NAME` on top.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

use clap::{Args, Subcommand, ValueEnum};
use serde::Serialize;
use serde_json::{Value, json};
use sqlly_core::ConnectionEnvironment;
use sqlly_lang::sqlmodel::DatabaseType;
use sqlly_ssrs::SsrsError;
use sqlly_ssrs::compare::{Side, compare};
use sqlly_ssrs::deploy::{
    ApplyOptions, ExportOptions, Outcome, TargetJob, TargetResult, deploy, export, plan_all, stage,
};
use sqlly_ssrs::folder::FolderLibrary;
use sqlly_ssrs::impact::{Confidence, Impact, ImpactTarget, Lookup, dependents_query, search};
use sqlly_ssrs::library::{Library, ReportServer, Wanted};
use sqlly_ssrs::place::Place;
use sqlly_ssrs::plan::{Action, MissingLogin, OverwritePolicy, Plan, SourceKey, TransferOptions};
use sqlly_ssrs::profiles::{
    ProfileStore, SavedMapping, ServerProfile, SignIn, backup_folder, staging_folder,
};
use sqlly_ssrs::readiness;
use sqlly_ssrs::record::{RunFile, SavedPlace, SavedRun, SavedServer};
use sqlly_ssrs::report::{Inventory, InventoryOptions, read_inventory};
use sqlly_ssrs::secret::{KeyringSecretStore, Secret, SecretStore};
use sqlly_ssrs::server::RemoteServer;
use sqlly_ssrs::sqlrefs::ObjectName;
use sqlly_ssrs::usage::{self, UsageLog};
use tokio_util::sync::CancellationToken;

use crate::agent::connections::{
    apply_database_override, load_store, resolve_connection, store_path,
};
use crate::agent::query::{cell_to_text, drain_events};
use crate::agent::{CliError, ExitCode, emit};

/// For pipelines: overrides the credential store for every server.
const PASSWORD_VARIABLE: &str = "SQLLY_REPORT_PASSWORD";

/// Boxed in the command list: the parser keeps every variant on the stack.
#[derive(Debug, clap::Args)]
pub struct SsrsArgs {
    #[command(subcommand)]
    pub action: SsrsAction,
}

#[derive(Debug, Subcommand)]
pub enum SsrsAction {
    /// Saved report servers.
    Servers {
        #[command(subcommand)]
        action: ServersAction,
    },
    /// Reports with their data sources, queries, parameters and subscriptions.
    Inventory {
        /// Saved server, or a folder with report files.
        place: String,
        /// Folder or item to look at. Can be repeated.
        #[arg(long = "path", value_name = "PATH")]
        paths: Vec<String>,
        /// Also read subscriptions.
        #[arg(long)]
        subscriptions: bool,
    },
    /// Reports that use a table, view, procedure or column.
    Impact {
        /// Saved server, or a folder with report files.
        place: String,
        /// Object name: `Orders`, `dbo.Orders` or `Sales.dbo.Orders`.
        #[arg(long)]
        object: String,
        /// Only reports that use this column of it.
        #[arg(long)]
        column: Option<String>,
        /// SQL Server connection saved in SQLly. Asks the database which views and procedures use the object.
        #[arg(long)]
        connection: Option<String>,
        /// Database to ask. Default: the one in the object name, else the connection's.
        #[arg(long, requires = "connection")]
        database: Option<String>,
    },
    /// Write reports to a folder of plain files.
    Export {
        /// Saved server.
        server: String,
        /// Empty folder, or an earlier export to update.
        #[arg(long)]
        to: PathBuf,
        #[command(flatten)]
        what: What,
        /// Remove files whose items are gone from the server.
        #[arg(long)]
        prune: bool,
    },
    /// Copy reports from one server to another. Shows the plan unless --write.
    Copy {
        /// Saved server to copy from.
        #[arg(long)]
        from: String,
        /// Saved server to copy to.
        #[arg(long)]
        to: String,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Put an export, or any folder of report files, on a server. Shows the plan unless --write.
    Import {
        #[arg(long)]
        from: PathBuf,
        /// Saved server.
        #[arg(long)]
        to: String,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Put reports from a server or folder on any number of servers. Shows the plans unless --write.
    Deploy {
        /// Saved server, or a folder with report files.
        #[arg(long)]
        from: String,
        /// Saved server. Repeat for each one.
        #[arg(long, required = true)]
        to: Vec<String>,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Differences between two servers, two folders, or one of each.
    Compare {
        left: String,
        right: String,
        #[arg(long = "path", value_name = "PATH")]
        paths: Vec<String>,
        #[arg(long)]
        security: bool,
        #[arg(long)]
        subscriptions: bool,
        /// Exit with 1 when anything differs.
        #[arg(long)]
        check: bool,
    },
    /// Runs, failures and unused reports, from the report server database.
    Usage {
        /// Saved server, or a folder with report files.
        place: String,
        /// SQL Server connection saved in SQLly. Default: the one set on the server.
        #[arg(long)]
        connection: Option<String>,
        /// Report server database.
        #[arg(long)]
        database: Option<String>,
    },
    /// What to check before moving to Power BI Report Server.
    Readiness {
        /// Saved server, or a folder with report files.
        place: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum ServersAction {
    List,
    /// Save a server, or change one with --update. The password goes to the OS credential store.
    Add(Box<AddServer>),
    /// Sign in and show the version.
    Test {
        name: String,
    },
    /// Forget a server and its passwords.
    Remove {
        name: String,
    },
    /// Change a data source on its way to this server.
    Map {
        /// The server things are copied to.
        name: String,
        /// Data source path at the source, or `REPORT#NAME` for one inside a report.
        #[arg(long)]
        source: String,
        #[arg(long)]
        connect_string: Option<String>,
        /// Stored login to use on this server; the password is read from stdin.
        #[arg(long)]
        user: Option<String>,
        /// The login is a Windows account.
        #[arg(long, requires = "user")]
        windows: bool,
        /// Drop the mapping.
        #[arg(long, conflicts_with_all = ["connect_string", "user"])]
        clear: bool,
    },
}

#[derive(Debug, Args)]
pub struct AddServer {
    name: String,
    /// Change a saved server. Options that are not given stay as they are; an empty value clears one.
    #[arg(long)]
    update: bool,
    /// Web service or web portal address, such as https://host/ReportServer.
    #[arg(long, required_unless_present = "update")]
    url: Option<String>,
    /// Web portal address, when it cannot be worked out.
    #[arg(long)]
    portal_url: Option<String>,
    /// Default: windows.
    #[arg(long, value_enum)]
    auth: Option<AuthArg>,
    /// DOMAIN\user, user@domain or a plain name.
    #[arg(long)]
    user: Option<String>,
    /// Read the password from stdin.
    #[arg(long)]
    password_stdin: bool,
    #[arg(long, value_enum)]
    environment: Option<EnvironmentArg>,
    /// Needed to give a production server another environment, which ends its write protection.
    #[arg(long, requires_all = ["update", "environment"])]
    leave_production: bool,
    /// PEM file with a company root certificate.
    #[arg(long)]
    ca_file: Option<PathBuf>,
    /// Do not check the server's certificate. Said again on every use.
    #[arg(long, value_name = "BOOL", num_args = 0..=1, require_equals = true, default_missing_value = "true")]
    accept_any_certificate: Option<bool>,
    /// Sign in over http:// although others on the network can read or relay it.
    #[arg(long, value_name = "BOOL", num_args = 0..=1, require_equals = true, default_missing_value = "true")]
    allow_http_sign_in: Option<bool>,
    /// Saved SQL Server connection with the report server database.
    #[arg(long)]
    usage_connection: Option<String>,
    #[arg(long)]
    usage_database: Option<String>,
    /// Database server to replace on the way here. Can be repeated.
    #[arg(long = "replace-server", value_name = "OLD=NEW")]
    replace_servers: Vec<String>,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum AuthArg {
    Windows,
    Basic,
    Anonymous,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum EnvironmentArg {
    Unset,
    Local,
    Dev,
    Test,
    Staging,
    Production,
}

/// Which items, and what goes along with them.
#[derive(Debug, Args, Clone)]
pub struct What {
    /// Folder or item to take. Can be repeated. Default: everything.
    #[arg(long = "path", value_name = "PATH")]
    paths: Vec<String>,
    /// Leave out the data sources, datasets and reports the chosen items need.
    #[arg(long)]
    no_dependencies: bool,
    /// Also take item security.
    #[arg(long)]
    security: bool,
    /// Also take subscriptions and the shared schedules they use.
    #[arg(long)]
    subscriptions: bool,
}

#[derive(Debug, Args)]
pub struct WriteArgs {
    #[command(flatten)]
    what: What,
    /// Folder on the target to put everything under.
    #[arg(long, default_value = "")]
    target_folder: String,
    /// Replace items that differ, after a backup. Default: leave them alone.
    #[arg(long)]
    overwrite: bool,
    /// With --overwrite, also replace shared data sources.
    #[arg(long, requires = "overwrite")]
    overwrite_data_sources: bool,
    /// Leave copied subscriptions turned on. They start sending right away.
    #[arg(long, requires = "subscriptions")]
    enable_subscriptions: bool,
    /// Leave parameter prompts and defaults as the definition has them.
    #[arg(long)]
    no_parameters: bool,
    /// Carry out the plan.
    #[arg(long)]
    write: bool,
    /// Production server that may be written to. Repeat for each one.
    #[arg(long, value_name = "NAME")]
    confirm_production: Vec<String>,
    /// Stop a server at its first error. Other servers go on.
    #[arg(long)]
    stop_on_error: bool,
    /// Where to keep copies of what is replaced.
    #[arg(long)]
    backup_dir: Option<PathBuf>,
    /// Keep the results in this file, for --retry. Other servers in it keep their entry; one with an unfinished run is refused.
    #[arg(long, value_name = "FILE")]
    save_result: Option<PathBuf>,
    /// Finish what did not work in an earlier --save-result file, with the choices made then. The file is brought up to date.
    #[arg(long, value_name = "FILE", conflicts_with_all = [
        "paths", "no_dependencies", "security", "subscriptions", "target_folder", "overwrite",
        "overwrite_data_sources", "enable_subscriptions", "no_parameters",
    ])]
    retry: Option<PathBuf>,
    /// With --retry: also take items that changed at the source since the earlier run, and replace what that run wrote of them. Finished items keep the version they got.
    #[arg(long, requires = "retry")]
    use_current_source: bool,
    /// With --retry: the source or a target is the same place as before, under another address.
    #[arg(long, requires = "retry")]
    accept_new_address: bool,
}

type Answer = Result<(String, Value, ExitCode), CliError>;

pub async fn run(action: SsrsAction, json: bool) -> ExitCode {
    let cancel = CancellationToken::new();
    let on_signal = cancel.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            eprintln!("Stopping after the current item...");
            on_signal.cancel();
        }
    });
    match answer(action, &cancel).await {
        Ok((text, data, code)) => {
            let printed = emit(json, Some(text), Ok(data));
            if code == ExitCode::Ok { printed } else { code }
        }
        Err(error) => emit(json, None, Err(error)),
    }
}

async fn answer(action: SsrsAction, cancel: &CancellationToken) -> Answer {
    let context = Context {
        store: ProfileStore::default_location(),
        secrets: KeyringSecretStore,
    };
    match action {
        SsrsAction::Servers { action } => context.servers(action).await,
        SsrsAction::Inventory {
            place,
            paths,
            subscriptions,
        } => {
            let inventory = context
                .inventory(&place, paths, subscriptions, cancel)
                .await?;
            Ok((
                inventory_text(&inventory),
                to_value(&inventory)?,
                ExitCode::Ok,
            ))
        }
        SsrsAction::Impact {
            place,
            object,
            column,
            connection,
            database,
        } => {
            let name = ObjectName::parse(&object)
                .ok_or_else(|| CliError::usage(format!("{object} is not an object name")))?;
            let lookup = match &connection {
                Some(connection) => Some(look_up(connection, database, &name).await?),
                None => None,
            };
            let target = ImpactTarget {
                object: name,
                column,
                lookup,
            };
            let inventory = context.inventory(&place, Vec::new(), true, cancel).await?;
            let impact = search(&inventory, &target);
            Ok((
                impact_text(&object, &impact, connection.is_some()),
                to_value(&impact)?,
                ExitCode::Ok,
            ))
        }
        SsrsAction::Export {
            server,
            to,
            what,
            prune,
        } => context.export(&server, to, what, prune, cancel).await,
        SsrsAction::Copy { from, to, write } => {
            context.transfer(&from, vec![to], write, cancel).await
        }
        SsrsAction::Import { from, to, write } => {
            if !from.is_dir() {
                return Err(CliError::usage(format!(
                    "{} is not a folder",
                    from.display()
                )));
            }
            let library = FolderLibrary::open(&from).map_err(error)?;
            let from = SavedPlace::folder(&from).map_err(error)?;
            context
                .transfer_from(&library, from, vec![to], write, cancel)
                .await
        }
        SsrsAction::Deploy { from, to, write } => context.transfer(&from, to, write, cancel).await,
        SsrsAction::Compare {
            left,
            right,
            paths,
            security,
            subscriptions,
            check,
        } => {
            let (a, b) = (context.place(&left)?, context.place(&right)?);
            let wanted = Wanted {
                security,
                subscriptions,
            };
            let rows = compare(a.library(), b.library(), &paths, wanted, cancel, &|_, _| {})
                .await
                .map_err(error)?;
            let odd: Vec<_> = rows.iter().filter(|r| r.side != Side::Same).collect();
            let mut doubts: BTreeMap<String, usize> = BTreeMap::new();
            for note in rows
                .iter()
                .filter(|r| r.side == Side::Same)
                .filter_map(|r| r.note.as_ref())
            {
                *doubts.entry(note.to_string()).or_default() += 1;
            }
            let mut text = String::new();
            for row in &odd {
                let what = match row.side {
                    Side::OnlyLeft => format!("only in {left}"),
                    Side::OnlyRight => format!("only in {right}"),
                    Side::Unknown => "cannot tell".into(),
                    _ => {
                        let parts: Vec<_> = row
                            .differences
                            .iter()
                            .map(|d| d.text().to_string())
                            .collect();
                        format!("differs: {}", parts.join(", "))
                    }
                };
                let note = row
                    .note
                    .as_ref()
                    .map(|n| format!(" ({n})"))
                    .unwrap_or_default();
                let _ = writeln!(text, "{}  {what}{note}", row.path);
            }
            let _ = write!(
                text,
                "{} the same, {} not",
                rows.len() - odd.len(),
                odd.len()
            );
            for (note, count) in doubts {
                let _ = write!(text, "\n{count} of the same ones: {note}");
            }
            let left_out: Vec<&str> = [(security, "security"), (subscriptions, "subscriptions")]
                .into_iter()
                .filter_map(|(compared, name)| (!compared).then_some(name))
                .collect();
            if !left_out.is_empty() {
                let _ = write!(
                    text,
                    "\nNot compared: {} (add --{})",
                    left_out.join(" and "),
                    left_out.join(" --")
                );
            }
            let code = if check && !odd.is_empty() {
                ExitCode::Error
            } else {
                ExitCode::Ok
            };
            Ok((text, to_value(&rows)?, code))
        }
        SsrsAction::Usage {
            place,
            connection,
            database,
        } => context.usage(&place, connection, database, cancel).await,
        SsrsAction::Readiness { place } => {
            let opened = context.place(&place)?;
            let info = opened.info().await.map_err(error)?;
            let inventory = context
                .read(opened.library(), Vec::new(), true, cancel)
                .await?;
            let findings = readiness::check(&inventory, info.as_ref());
            let mut text = String::new();
            for finding in &findings {
                let level = match finding.level {
                    readiness::Level::Blocker => "STOP",
                    readiness::Level::Action => "TODO",
                    readiness::Level::Info => "NOTE",
                };
                let _ = writeln!(text, "{level}  {}\n      {}", finding.title, finding.detail);
                for item in &finding.items {
                    let _ = writeln!(text, "      - {item}");
                }
                if let Some(source) = &finding.source {
                    let _ = writeln!(text, "      {source}");
                }
            }
            Ok((
                text.trim_end().to_owned(),
                to_value(&findings)?,
                ExitCode::Ok,
            ))
        }
    }
}

struct Context {
    store: ProfileStore,
    secrets: KeyringSecretStore,
}

impl Context {
    /// A saved server by name, or else a folder.
    fn place(&self, name: &str) -> Result<Place, CliError> {
        let saved = self
            .store
            .list()
            .map_err(error)?
            .into_iter()
            .find(|p| p.id == name || p.name.eq_ignore_ascii_case(name));
        if let Some(profile) = saved {
            let server = self.open(&profile)?;
            return Ok(Place::Server(Box::new(server), Box::new(profile)));
        }
        let folder = PathBuf::from(name);
        if folder.is_dir() {
            return FolderLibrary::open(&folder)
                .map(Place::Folder)
                .map_err(error);
        }
        Err(CliError::not_found(format!(
            "{name} is neither a saved report server nor a folder; `sqlly-cli ssrs servers list` shows the saved ones"
        )))
    }

    fn open(&self, profile: &ServerProfile) -> Result<RemoteServer, CliError> {
        self.connect(profile).map_err(error)
    }

    fn connect(&self, profile: &ServerProfile) -> sqlly_ssrs::Result<RemoteServer> {
        for warning in profile.warnings() {
            eprintln!("warning: {}: {warning}", profile.name);
        }
        match std::env::var(PASSWORD_VARIABLE) {
            Ok(password) if !password.is_empty() => profile.connect(Some(Secret::new(password))),
            _ => profile.open(&self.secrets),
        }
    }

    async fn read(
        &self,
        library: &dyn Library,
        scope: Vec<String>,
        subscriptions: bool,
        cancel: &CancellationToken,
    ) -> Result<Inventory, CliError> {
        let options = InventoryOptions {
            scope,
            subscriptions,
        };
        read_inventory(library, &options, cancel, &|_, _| {})
            .await
            .map_err(error)
    }

    async fn inventory(
        &self,
        place: &str,
        scope: Vec<String>,
        subscriptions: bool,
        cancel: &CancellationToken,
    ) -> Result<Inventory, CliError> {
        let place = self.place(place)?;
        self.read(place.library(), scope, subscriptions, cancel)
            .await
    }

    async fn servers(&self, action: ServersAction) -> Answer {
        match action {
            ServersAction::List => {
                let servers = self.store.list().map_err(error)?;
                let mut text = String::new();
                for server in &servers {
                    let production = if server.is_production() {
                        "  production"
                    } else {
                        ""
                    };
                    let _ = writeln!(text, "{}  {}{production}", server.name, server.url);
                }
                if text.is_empty() {
                    text = "No saved report servers. Add one: sqlly-cli ssrs servers add NAME --url https://host/ReportServer --user 'DOMAIN\\name' --password-stdin".into();
                }
                Ok((
                    text.trim_end().to_owned(),
                    to_value(&servers)?,
                    ExitCode::Ok,
                ))
            }
            ServersAction::Add(add) => {
                let saved = self
                    .store
                    .list()
                    .map_err(error)?
                    .into_iter()
                    .find(|p| p.name.eq_ignore_ascii_case(&add.name));
                let mut profile = match (saved, add.update) {
                    (Some(profile), true) => profile,
                    (None, false) => ServerProfile {
                        name: add.name.clone(),
                        ..ServerProfile::default()
                    },
                    (Some(profile), false) => {
                        return Err(CliError::usage(format!(
                            "there already is a report server named {}. Add --update to change it; what you do not name stays as it is",
                            profile.name
                        )));
                    }
                    (None, true) => {
                        return Err(CliError::not_found(format!(
                            "there is no saved report server named {}",
                            add.name
                        )));
                    }
                };
                add.change(&mut profile)?;
                let password = if add.password_stdin {
                    Some(read_password()?)
                } else {
                    None
                };
                self.store.save(&profile).map_err(error)?;
                if let Some(password) = password {
                    self.secrets
                        .set(&profile.password_account(), &password)
                        .map_err(error)?;
                }
                let mut text = format!("Saved {}.", profile.name);
                for warning in profile.warnings() {
                    let _ = write!(text, "\nwarning: {warning}");
                }
                Ok((text, to_value(&profile)?, ExitCode::Ok))
            }
            ServersAction::Test { name } => {
                let profile = self.store.find(&name).map_err(error)?;
                let info = self.open(&profile)?.info().await.map_err(error)?;
                let mut text = format!("{} {} ({})", info.product, info.version, info.edition);
                if let Some(problem) = &info.rest_problem {
                    let _ = write!(
                        text,
                        "\nPower BI reports, workbooks and KPIs are not available: {problem}"
                    );
                }
                Ok((text, to_value(&info)?, ExitCode::Ok))
            }
            ServersAction::Remove { name } => {
                let profile = self.store.find(&name).map_err(error)?;
                self.store
                    .remove(&profile.id, &self.secrets)
                    .map_err(error)?;
                Ok((
                    format!("Removed {}.", profile.name),
                    json!({"removed": profile.name}),
                    ExitCode::Ok,
                ))
            }
            ServersAction::Map {
                name,
                source,
                connect_string,
                user,
                windows,
                clear,
            } => {
                let mut profile = self.store.find(&name).map_err(error)?;
                let key = match source.split_once('#') {
                    Some((report, name)) => SourceKey::embedded(report, name),
                    None => SourceKey::shared(&source),
                };
                let at = profile.mappings.iter().position(|m| m.key == key);
                let earlier = at.map(|at| profile.mappings.remove(at));
                let account = profile.mapping_account(&key);
                if clear {
                    self.store.save(&profile).map_err(error)?;
                    self.secrets.delete(&account).map_err(error)?;
                } else {
                    if connect_string.is_none() && user.is_none() {
                        return Err(CliError::usage("give --connect-string, --user, or --clear"));
                    }
                    // What is not named stays as it was.
                    let mut mapping = earlier.unwrap_or(SavedMapping {
                        key,
                        connect_string: None,
                        user_name: None,
                        windows: false,
                    });
                    mapping.connect_string = connect_string.or(mapping.connect_string);
                    let password = if user.is_some() {
                        mapping.user_name = user;
                        mapping.windows = windows;
                        Some(read_password()?)
                    } else {
                        None
                    };
                    profile.mappings.push(mapping);
                    self.store.save(&profile).map_err(error)?;
                    if let Some(password) = password {
                        self.secrets.set(&account, &password).map_err(error)?;
                    }
                }
                Ok((
                    format!(
                        "{} has {} mapping(s).",
                        profile.name,
                        profile.mappings.len()
                    ),
                    to_value(&profile.mappings)?,
                    ExitCode::Ok,
                ))
            }
        }
    }

    async fn export(
        &self,
        server: &str,
        to: PathBuf,
        what: What,
        prune: bool,
        cancel: &CancellationToken,
    ) -> Answer {
        let place = self.place(server)?;
        let options = ExportOptions {
            transfer: what.options(),
            remove_missing: prune,
        };
        let report = export(
            place.library(),
            &to,
            &options,
            cancel,
            &|done, total, path| {
                tracing::debug!(done, total, path, "export");
            },
        )
        .await
        .map_err(error)?;
        let mut text = format!("Wrote {} item(s) to {}.", report.written, to.display());
        if report.removed > 0 {
            let _ = write!(
                text,
                "\nRemoved {} that are gone from the server.",
                report.removed
            );
        }
        for why in [&report.not_removed, &report.portal_unread]
            .into_iter()
            .flatten()
        {
            let _ = write!(text, "\nwarning: {why}");
        }
        for (path, why) in &report.failed {
            let _ = write!(text, "\nfailed: {path}: {why}");
        }
        for path in &report.unsupported {
            let _ = write!(text, "\nnot exported (this kind cannot be): {path}");
        }
        for path in &report.passwords_in_reports {
            let _ = write!(
                text,
                "\nwarning: {path} has a password typed into its definition, and so does the exported file"
            );
        }
        write_logins(&mut text, &report.missing_logins);
        let code = if report.cancelled {
            ExitCode::Cancelled
        } else if report.failed.is_empty()
            && report.not_removed.is_none()
            && report.portal_unread.is_none()
        {
            ExitCode::Ok
        } else {
            ExitCode::Error
        };
        Ok((text, to_value(&report)?, code))
    }

    async fn transfer(
        &self,
        from: &str,
        to: Vec<String>,
        write: WriteArgs,
        cancel: &CancellationToken,
    ) -> Answer {
        let place = self.place(from)?;
        let saved = place.saved().map_err(error)?;
        self.transfer_from(place.library(), saved, to, write, cancel)
            .await
    }

    async fn transfer_from(
        &self,
        source: &dyn Library,
        from: SavedPlace,
        to: Vec<String>,
        write: WriteArgs,
        cancel: &CancellationToken,
    ) -> Answer {
        let mut options = write.what.options();
        options.target_folder = write.target_folder.clone();
        options.parameters = !write.no_parameters;
        options.enable_subscriptions = write.enable_subscriptions;
        options.overwrite_data_sources = write.overwrite_data_sources;
        if write.overwrite {
            options.policy = OverwritePolicy::Overwrite;
        }
        let mut profiles: Vec<ServerProfile> = Vec::new();
        for name in &to {
            let profile = self.store.find(name).map_err(error)?;
            if !profiles.iter().any(|p| p.id == profile.id) {
                profiles.push(profile);
            }
        }
        if write.write {
            let missing: Vec<&str> = profiles
                .iter()
                .filter(|p| p.is_production() && !write.confirms(p))
                .map(|p| p.name.as_str())
                .collect();
            if !missing.is_empty() {
                return Err(CliError::policy(
                    format!(
                        "{} is a production server. Nothing was written",
                        missing.join(", ")
                    ),
                    Some(format!("add --confirm-production \"{}\"", missing[0])),
                ));
            }
        }

        let mut targets = Vec::new();
        for profile in profiles {
            let place = SavedPlace::server(&profile).map_err(error)?;
            // A retry has the folder of the first run, and is checked with it.
            let above = write.target_folder.trim_matches('/');
            if write.retry.is_none() && above.is_empty() && place.is_same_server(&from) {
                return Err(CliError::usage(format!(
                    "{} is the source itself",
                    profile.name
                )));
            }
            targets.push((profile, place));
        }

        // Before the first write: a record that cannot be kept, or that another
        // run is using, is found out now.
        let retried = write.retry.as_deref();
        let (mut held, earlier) = match retried {
            Some(file) => {
                let mut run = SavedRun::read(file).map_err(error)?;
                let held = write.write.then(|| RunFile::open(file));
                let held = held.transpose().map_err(error)?;
                if let Some(held) = &held {
                    run.clone_from(&held.run);
                }
                (held, run)
            }
            None => (None, SavedRun::default()),
        };
        // The file to bring up to date. The one a retry reads stays locked too.
        let mut _read_from = None;
        if let Some(file) = write.save_result.as_deref().filter(|_| write.write)
            && !held.as_ref().is_some_and(|h| h.is(file))
        {
            let other = RunFile::open(file).map_err(error)?;
            for (profile, _) in &targets {
                if other.run.find(profile).is_some_and(|s| s.retry().is_some()) {
                    return Err(CliError::usage(format!(
                        "{file} has a run to {name} that is not finished. Finish it with --retry {file}, or keep this one in another file",
                        file = file.display(),
                        name = profile.name
                    )));
                }
            }
            _read_from = held.replace(other);
        }

        // A retry has its own list per server, so servers run one after the other.
        let mut rounds: Vec<(TransferOptions, Vec<Goal>)> = Vec::new();
        let mut text = String::new();
        let mut code = ExitCode::Ok;
        if let Some(file) = retried {
            for (profile, place) in targets {
                let Some(saved) = earlier.find(&profile) else {
                    return Err(CliError::usage(format!(
                        "{} has nothing about {}, or that was another saved server with this name",
                        file.display(),
                        profile.name
                    )));
                };
                saved
                    .check(&from, &place, write.accept_new_address)
                    .map_err(|e| {
                        let mut e = error(e);
                        if saved.check(&from, &place, true).is_ok() {
                            e.body.hint = Some("add --accept-new-address if it is the same place under another address".into());
                        }
                        e
                    })?;
                match saved.retry() {
                    Some(again) => {
                        let again = TransferOptions {
                            current_source: write.use_current_source,
                            ..again
                        };
                        let goal = Goal {
                            profile,
                            place,
                            earlier: Some(saved.clone()),
                        };
                        rounds.push((again, vec![goal]));
                    }
                    None => {
                        let _ = writeln!(text, "{}: nothing to retry.", profile.name);
                        if let Some(why) = &saved.result.portal_unread {
                            code = ExitCode::Error;
                            let _ = writeln!(text, "  {why}. A new run takes them.");
                        }
                        // In the new file as well, when there is one.
                        if let Some(held) = &mut held {
                            held.run.put(saved.clone());
                        }
                    }
                }
            }
        } else {
            let goals = targets.into_iter().map(|(profile, place)| Goal {
                profile,
                place,
                earlier: None,
            });
            rounds.push((options, goals.collect()));
        }
        if let Some(held) = &held {
            held.save().map_err(error)?;
        }
        if rounds.is_empty() {
            let all = if code == ExitCode::Ok {
                "Nothing to retry."
            } else {
                text.trim()
            };
            return Ok((all.to_owned(), json!([]), code));
        }

        let mut data = Vec::new();
        for (options, goals) in rounds {
            let mut report = Report {
                source: &from,
                text: &mut text,
                data: &mut data,
                code: &mut code,
                record: &mut held,
            };
            let done = self
                .round(source, &options, &goals, &write, cancel, &mut report)
                .await;
            if let Err(problem) = done {
                if text.is_empty() && data.is_empty() {
                    return Err(problem);
                }
                // What earlier rounds did has to be told.
                let names: Vec<&str> = goals.iter().map(|g| g.profile.name.as_str()).collect();
                let _ = writeln!(text, "\n{}: {}", names.join(", "), problem.body.message);
                data.push(json!({"server": names.join(", "), "error": problem.body.message}));
                code = problem.exit;
                if cancel.is_cancelled() {
                    code = ExitCode::Cancelled;
                    break;
                }
            }
        }
        if !write.write {
            text.push_str("\nNothing was written. Add --write to carry this out.");
        }
        Ok((text.trim().to_owned(), Value::Array(data), code))
    }

    async fn round(
        &self,
        source: &dyn Library,
        options: &TransferOptions,
        goals: &[Goal],
        write: &WriteArgs,
        cancel: &CancellationToken,
        report: &mut Report<'_>,
    ) -> Result<(), CliError> {
        let staged = stage(source, &staging_folder(), options, cancel, &|_, _, _| {})
            .await
            .map_err(error)?;
        for (path, why) in &staged.report.failed {
            *report.code = ExitCode::Error;
            let _ = writeln!(
                report.text,
                "cannot be read at the source, left out: {path}: {why}"
            );
        }
        for path in &staged.report.unsupported {
            let _ = writeln!(report.text, "left out, this kind cannot be copied: {path}");
        }
        if let Some(why) = &staged.report.portal_unread {
            *report.code = ExitCode::Error;
            let _ = writeln!(report.text, "warning: {why}");
        }
        let source = staged.library.as_ref();
        let not_read: Vec<String> = staged.report.failed.iter().map(|f| f.0.clone()).collect();
        let whole = options;
        // A retry has only what the first run knew of, so what that one could
        // not list is still missing afterwards.
        let portal_unread = |goal: &Goal| {
            let now = staged.report.portal_unread.clone();
            now.or_else(|| goal.earlier.as_ref()?.result.portal_unread.clone())
        };
        // What could not be staged is reported above, not an error in the scope.
        let Some(options) = staged.options(options).await.map_err(error)? else {
            for goal in goals {
                let result = TargetResult {
                    target: goal.profile.name.clone(),
                    not_read: not_read.clone(),
                    portal_unread: portal_unread(goal),
                    ..TargetResult::default()
                };
                report.remember(goal, whole, result);
            }
            return report.save();
        };
        // A server that cannot be opened must not keep the others waiting.
        let mut lost = Vec::new();
        let mut opened = Vec::new();
        let mut targets: Vec<(Arc<dyn ReportServer>, _)> = Vec::new();
        for goal in goals {
            let profile = &goal.profile;
            let link = self.connect(profile).and_then(|server| {
                let mapping = profile.load_mapping(&self.secrets)?;
                Ok((Arc::new(server) as Arc<dyn ReportServer>, mapping))
            });
            match link {
                Ok(link) => {
                    opened.push(goal);
                    targets.push(link);
                }
                Err(e) => lost.push((goal, e)),
            }
        }
        let plans = plan_all(source, &targets, &options, cancel, &|_, _, _| {}).await;
        let mut jobs = Vec::new();
        for ((goal, (server, mapping)), plan) in opened.into_iter().zip(targets).zip(plans) {
            match plan {
                Ok(plan) => jobs.push((
                    goal,
                    TargetJob {
                        server,
                        plan,
                        mapping,
                        how: ApplyOptions {
                            backup_root: write.backup_dir.clone().unwrap_or_else(backup_folder),
                            stop_on_error: write.stop_on_error,
                            production: goal.profile.is_production(),
                            production_confirmed: write.confirms(&goal.profile),
                        },
                    },
                )),
                Err(SsrsError::Cancelled) => return Err(CliError::cancelled("cancelled")),
                Err(e) => lost.push((goal, e)),
            }
        }
        for (goal, e) in lost {
            let profile = &goal.profile;
            *report.code = ExitCode::Error;
            let _ = writeln!(report.text, "\n{}: {e}", profile.name);
            report
                .data
                .push(json!({"server": profile.name, "error": e.to_string()}));
            let mut result = staged
                .not_reached(profile.name.clone(), &options, e.text())
                .await
                .map_err(error)?;
            result.not_read.clone_from(&not_read);
            result.portal_unread = portal_unread(goal);
            report.remember(goal, whole, result);
        }
        if !write.write {
            for (goal, job) in &jobs {
                let profile = &goal.profile;
                plan_text(report.text, profile, &job.plan);
                report
                    .data
                    .push(json!({"server": profile.name, "plan": job.plan}));
            }
            return Ok(());
        }
        let (goals, jobs): (Vec<&Goal>, Vec<TargetJob>) = jobs.into_iter().unzip();
        // Should this process not get to the end, a retry checks every item.
        for (goal, job) in goals.iter().zip(&jobs) {
            let result = TargetResult {
                not_read: not_read.clone(),
                portal_unread: portal_unread(goal),
                ..TargetResult::unreported(&job.plan)
            };
            report.remember(goal, whole, result);
        }
        report.save()?;
        let done = deploy(source, &jobs, &options, cancel, &|_, _, _, _| {}).await;
        for (goal, mut result) in goals.into_iter().zip(done) {
            let name = &goal.profile.name;
            result.not_read.clone_from(&not_read);
            result.portal_unread = portal_unread(goal);
            result_text(report.text, name, &result);
            if !result.is_clean() && *report.code == ExitCode::Ok {
                *report.code = ExitCode::Error;
            }
            report.data.push(json!({"server": name, "result": result}));
            report.remember(goal, whole, result);
        }
        if cancel.is_cancelled() {
            *report.code = ExitCode::Cancelled;
        }
        report.save()
    }

    async fn usage(
        &self,
        place: &str,
        connection: Option<String>,
        database: Option<String>,
        cancel: &CancellationToken,
    ) -> Answer {
        let opened = self.place(place)?;
        let saved = match &opened {
            Place::Server(_, profile) => Some(profile.as_ref()),
            Place::Folder(_) => None,
        };
        let connection = connection
            .or_else(|| saved.and_then(|p| p.usage_connection.clone()))
            .ok_or_else(|| {
                CliError::usage("usage is only in the report server database: name a SQL Server connection with --connection")
            })?;
        let database = database
            .or_else(|| saved.and_then(|p| p.usage_database.clone()))
            .unwrap_or_else(|| usage::DEFAULT_DATABASE.to_owned());
        let profile = resolve_connection(&load_store(&store_path())?, &connection)?;
        let services = sqlly_services::Services::new();
        let mut sets = Vec::new();
        for sql in [
            usage::usage_query(&database),
            usage::retention_query(&database),
        ] {
            let rows = text_rows(&services, &profile, &sql).await?;
            sets.push(rows);
        }
        let log = UsageLog::from_rows(&sets[0], &sets[1]);
        let inventory = self
            .read(opened.library(), Vec::new(), true, cancel)
            .await?;
        let unused = usage::unused(&inventory, &log);
        let mut text = String::new();
        let since = log.first_run.map_or_else(
            || "an unknown date".to_owned(),
            |d| d.format("%Y-%m-%d").to_string(),
        );
        let kept = log
            .days_kept
            .map(|d| format!(", kept for {d} days"))
            .unwrap_or_default();
        let _ = writeln!(text, "Execution log since {since}{kept}.");
        for r in &log.reports {
            let last = r
                .last_run
                .map(|d| d.format("%Y-%m-%d").to_string())
                .unwrap_or_default();
            let failed = if r.failures > 0 {
                format!(
                    ", {} failed ({})",
                    r.failures,
                    r.failure_status.as_deref().unwrap_or("no status")
                )
            } else {
                String::new()
            };
            let _ = writeln!(
                text,
                "{}  {} run(s) by {} user(s), last {last}{failed}",
                r.path, r.runs, r.users
            );
        }
        if let Some(why) = &inventory.portal_unread {
            let _ = writeln!(text, "\nwarning: {why}");
        }
        let doubt = log.doubt(&inventory);
        match &doubt {
            Some(why) => {
                let _ = writeln!(text, "\nCannot tell which reports are unused. {why}.");
            }
            None => {
                let _ = writeln!(text, "\nNo run in the log ({})", unused.len());
            }
        }
        for u in &unused {
            let shown = if u.used_by.is_empty() {
                String::new()
            } else {
                format!(
                    "  shown by {}, which the log does not record",
                    u.used_by.join(", ")
                )
            };
            let _ = writeln!(text, "  {}{shown}", u.path);
        }
        Ok((
            text.trim_end().to_owned(),
            json!({"log": log, "unused": unused, "doubt": doubt.map(|d| d.to_string())}),
            ExitCode::Ok,
        ))
    }
}

/// A server to write to, with what an earlier run did there when this is a retry.
struct Goal {
    profile: ServerProfile,
    place: SavedPlace,
    earlier: Option<SavedServer>,
}

struct Report<'a> {
    source: &'a SavedPlace,
    text: &'a mut String,
    data: &'a mut Vec<Value>,
    code: &'a mut ExitCode,
    /// Only when something is written and there is a file to keep it in.
    record: &'a mut Option<RunFile>,
}

impl Report<'_> {
    fn remember(&mut self, goal: &Goal, options: &TransferOptions, result: TargetResult) {
        if let Some(held) = self.record {
            held.run.put(SavedServer::new(
                self.source.clone(),
                goal.place.clone(),
                options.clone(),
                result,
                goal.earlier.as_ref(),
            ));
        }
    }

    fn save(&self) -> Result<(), CliError> {
        match &*self.record {
            Some(held) => held.save().map_err(error),
            None => Ok(()),
        }
    }
}

impl AddServer {
    /// Only what was given. An empty value clears an optional one.
    fn change(&self, profile: &mut ServerProfile) -> Result<(), CliError> {
        let optional = |given: &Option<String>, to: &mut Option<String>| {
            if let Some(value) = given {
                *to = Some(value.trim().to_owned()).filter(|v| !v.is_empty());
            }
        };
        if let Some(url) = &self.url {
            profile.url.clone_from(url);
        }
        optional(&self.portal_url, &mut profile.portal_url);
        optional(&self.usage_connection, &mut profile.usage_connection);
        optional(&self.usage_database, &mut profile.usage_database);
        if let Some(auth) = self.auth {
            profile.sign_in = match auth {
                AuthArg::Windows => SignIn::Windows,
                AuthArg::Basic => SignIn::Basic,
                AuthArg::Anonymous => SignIn::Anonymous,
            };
        }
        if let Some(user) = &self.user {
            profile.user_name.clone_from(user);
        }
        if let Some(environment) = self.environment {
            let environment = match environment {
                EnvironmentArg::Unset => ConnectionEnvironment::Unset,
                EnvironmentArg::Local => ConnectionEnvironment::Local,
                EnvironmentArg::Dev => ConnectionEnvironment::Dev,
                EnvironmentArg::Test => ConnectionEnvironment::Test,
                EnvironmentArg::Staging => ConnectionEnvironment::Staging,
                EnvironmentArg::Production => ConnectionEnvironment::Production,
            };
            if profile.is_production()
                && environment != ConnectionEnvironment::Production
                && !self.leave_production
            {
                return Err(CliError::policy(
                    format!(
                        "{} is a production server. Nothing was changed",
                        profile.name
                    ),
                    Some("add --leave-production if it no longer is one".into()),
                ));
            }
            profile.environment = environment;
        }
        if let Some(file) = &self.ca_file {
            profile.ca_file = Some(file.clone()).filter(|f| !f.as_os_str().is_empty());
        }
        if let Some(on) = self.accept_any_certificate {
            profile.accept_any_certificate = on;
        }
        if let Some(on) = self.allow_http_sign_in {
            profile.allow_plain_auth = on;
        }
        if !self.replace_servers.is_empty() {
            profile.server_names = self
                .replace_servers
                .iter()
                .filter(|pair| !pair.is_empty())
                .map(|pair| {
                    pair.split_once('=')
                        .map(|(a, b)| (a.trim().to_owned(), b.trim().to_owned()))
                        .filter(|(a, b)| !a.is_empty() && !b.is_empty())
                        .ok_or_else(|| CliError::usage(format!("write {pair} as OLD=NEW")))
                })
                .collect::<Result<_, _>>()?;
        }
        Ok(())
    }
}

/// The first result set as text, `None` for NULL.
async fn text_rows(
    services: &sqlly_services::Services,
    profile: &sqlly_core::ConnectionProfile,
    sql: &str,
) -> Result<Vec<Vec<Option<String>>>, CliError> {
    let handle = services
        .queries
        .execute_full_values(profile, None, sql, 0)
        .await
        .map_err(CliError::from)?;
    let (found, _, _, _) = drain_events(services, handle, 0, 300).await?;
    Ok(found
        .into_iter()
        .next()
        .map(|set| {
            set.rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|c| Some(cell_to_text(c)).filter(|t| !t.is_empty()))
                        .collect()
                })
                .collect()
        })
        .unwrap_or_default())
}

/// Asks a database what uses the object.
async fn look_up(
    connection: &str,
    database: Option<String>,
    object: &ObjectName,
) -> Result<Lookup, CliError> {
    let profile = resolve_connection(&load_store(&store_path())?, connection)?;
    if !matches!(
        profile.database_type,
        DatabaseType::SqlServer | DatabaseType::AzureSqlDatabase
    ) {
        return Err(CliError::usage(format!(
            "{} is not a SQL Server connection",
            profile.name
        )));
    }
    let profile = apply_database_override(profile, database.or_else(|| object.database.clone()))?;
    let services = sqlly_services::Services::new();
    let rows = text_rows(&services, &profile, &dependents_query(object)).await?;
    Lookup::from_rows(&rows, object).map_err(error)
}

fn impact_text(object: &str, impact: &Impact, asked: bool) -> String {
    let mut text = String::new();
    for (confidence, heading) in [
        (Confidence::Certain, "Uses it"),
        (Confidence::Possible, "May use it"),
        (Confidence::Unknown, "Cannot tell"),
    ] {
        let some: Vec<_> = impact
            .hits
            .iter()
            .filter(|h| h.confidence == confidence)
            .collect();
        if !some.is_empty() {
            let _ = writeln!(text, "{heading} ({})", some.len());
            for hit in some {
                let _ = writeln!(
                    text,
                    "  {}  [{}] {}",
                    hit.path,
                    hit.dataset,
                    hit.reason.text()
                );
            }
        }
    }
    if impact.hits.is_empty() {
        let _ = writeln!(text, "No query that SQLly can read names {object}.");
    }
    if !impact.not_searched.is_empty() {
        let _ = writeln!(text, "Not searched ({})", impact.not_searched.len());
        for (path, why) in &impact.not_searched {
            let _ = writeln!(text, "  {path}  {why}");
        }
    }
    if !impact.maybe_views.is_empty() {
        let _ = writeln!(
            text,
            "{} other report(s) read tables or views that were not looked up. One of those could be a view on {object}.",
            impact.maybe_views.len()
        );
    }
    if let Some(database) = &impact.looked_up_in {
        let _ = writeln!(
            text,
            "Views and procedures were looked up in {database} on this connection. Reports that read a database of the same name on another server were judged by it too."
        );
    }
    if !impact.looked_up {
        text.push_str(if asked {
            "This login may not see every definition in the database, so views and procedures can be missing.\n"
        } else {
            "Views and procedures were not looked up. Add --connection NAME to ask the database.\n"
        });
    }
    text.trim_end().to_owned()
}

impl What {
    fn options(&self) -> TransferOptions {
        TransferOptions {
            scope: self.paths.clone(),
            dependencies: !self.no_dependencies,
            security: self.security,
            subscriptions: self.subscriptions,
            ..TransferOptions::default()
        }
    }
}

impl WriteArgs {
    fn confirms(&self, profile: &ServerProfile) -> bool {
        self.confirm_production
            .iter()
            .any(|n| n.eq_ignore_ascii_case(&profile.name))
    }
}

fn plan_text(text: &mut String, profile: &ServerProfile, plan: &Plan) {
    let production = if profile.is_production() {
        " (production)"
    } else {
        ""
    };
    let _ = writeln!(
        text,
        "\n{}{production}: {} to create, {} to replace, {} unchanged, {} kept as they are, {} conflict(s)",
        profile.name,
        plan.count(Action::Create),
        plan.count(Action::Update),
        plan.count(Action::Unchanged),
        plan.count(Action::Skip),
        plan.count(Action::Conflict),
    );
    for item in &plan.items {
        let word = match item.action {
            Action::Create => "create",
            Action::Update => "replace",
            Action::Skip => "keep",
            Action::Conflict => "conflict",
            Action::Unchanged if item.notes.is_empty() => continue,
            Action::Unchanged => "same",
        };
        let mut why: Vec<String> = item
            .differences
            .iter()
            .map(|d| d.text().to_string())
            .collect();
        why.extend(item.notes.iter().map(ToString::to_string));
        let why = if why.is_empty() {
            String::new()
        } else {
            format!("  ({})", why.join("; "))
        };
        let _ = writeln!(text, "  {word:<8} {}{why}", item.path);
    }
    for name in &plan.schedules {
        let _ = writeln!(text, "  create   shared schedule {name}");
    }
    write_logins(text, &plan.missing_logins);
    if plan.has_writes() {
        let _ = writeln!(text, "\nNot carried over:");
        for line in &plan.not_carried {
            let _ = writeln!(text, "  - {line}");
        }
    }
}

fn result_text(text: &mut String, name: &str, result: &TargetResult) {
    let _ = writeln!(
        text,
        "\n{name}: {} created, {} replaced, {} partly done, {} not known, {} unchanged, {} kept, {} conflict(s), {} failed, {} not tried",
        result.count(Outcome::Created),
        result.count(Outcome::Updated),
        result.count(Outcome::Partial),
        result.count(Outcome::Unknown),
        result.count(Outcome::Unchanged),
        result.count(Outcome::Skipped),
        result.count(Outcome::Conflict),
        result.count(Outcome::Failed),
        result.count(Outcome::NotRun),
    );
    for problem in [&result.error, &result.portal_unread].into_iter().flatten() {
        let _ = writeln!(text, "  {problem}");
    }
    for item in result.items.iter().filter(|i| {
        i.outcome.can_retry() || (!i.messages.is_empty() && i.outcome != Outcome::Skipped)
    }) {
        let word = match item.outcome {
            Outcome::Partial => "partly",
            Outcome::Unknown => "not known",
            Outcome::Conflict => "conflict",
            Outcome::Failed => "failed",
            Outcome::NotRun => "not run",
            _ => "note",
        };
        let _ = writeln!(
            text,
            "  {word:<9} {}  {}",
            item.path,
            item.messages
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ")
        );
    }
    if let Some(folder) = &result.backup {
        let _ = writeln!(text, "  Backup of what was replaced: {}", folder.display());
    }
    if !result.backup_lacks.is_empty() {
        let _ = writeln!(text, "  The backup does not have these passwords:");
        for login in &result.backup_lacks {
            let _ = writeln!(text, "  - {}", login.key);
        }
    }
    write_logins(text, &result.missing_logins);
}

fn write_logins(text: &mut String, missing: &[MissingLogin]) {
    let (typed, stored): (Vec<_>, Vec<_>) = missing.iter().partition(|m| m.in_connection_string);
    if !stored.is_empty() {
        let _ = write!(
            text,
            "\nThese data sources need their password entered again. Report servers never give it back:"
        );
        for login in stored {
            let user = login.user_name.as_deref().unwrap_or("no account name");
            let _ = write!(text, "\n  - {} ({user})", login.key);
        }
        text.push('\n');
    }
    if !typed.is_empty() {
        let _ = write!(
            text,
            "\nThese data sources have a password in their connection string, which is not in the files:"
        );
        for login in typed {
            let _ = write!(text, "\n  - {}", login.key);
        }
        text.push('\n');
    }
}

fn inventory_text(inventory: &Inventory) -> String {
    let mut text = String::new();
    for entry in &inventory.entries {
        let _ = writeln!(text, "{}  {}", entry.path, entry.kind.wire_name());
        if let Some(problem) = &entry.problem {
            let _ = writeln!(text, "    problem: {problem}");
        }
        if let Some(link) = &entry.link {
            let _ = writeln!(text, "    shows: {link}");
        }
        for dataset in &entry.datasets {
            let objects: Vec<String> = dataset
                .usage
                .objects
                .iter()
                .map(|o| o.object.to_string())
                .collect();
            let unsure = if dataset.usage.uncertain.is_some() {
                " (not all of it is known)"
            } else {
                ""
            };
            let _ = writeln!(text, "    {}: {}{unsure}", dataset.name, objects.join(", "));
        }
        for subscription in &entry.subscriptions {
            let off = if subscription.active { "" } else { " (off)" };
            let _ = writeln!(
                text,
                "    subscription: {}{off}",
                subscription
                    .description
                    .as_deref()
                    .unwrap_or(&subscription.delivery_extension)
            );
        }
    }
    if let Some(why) = &inventory.portal_unread {
        let _ = writeln!(text, "warning: {why}");
    }
    for (path, why) in &inventory.unread_sources {
        let _ = writeln!(text, "{path}  DataSource\n    problem: {why}");
    }
    let _ = write!(
        text,
        "{} item(s), {} with queries",
        inventory.items.len(),
        inventory.entries.len()
    );
    text
}

fn to_value(value: &impl Serialize) -> Result<Value, CliError> {
    serde_json::to_value(value).map_err(|e| CliError::internal(e.to_string()))
}

/// One line from stdin, so a password is never an argument.
fn read_password() -> Result<Secret, CliError> {
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .map_err(|e| CliError::io(e.to_string()))?;
    let password = line.trim_end_matches(['\r', '\n']);
    if password.is_empty() {
        return Err(CliError::usage(
            "the password is read from stdin, and nothing came",
        ));
    }
    Ok(Secret::new(password))
}

fn error(error: SsrsError) -> CliError {
    let message = error.to_string();
    match error {
        SsrsError::Invalid(_) | SsrsError::Changed(_) | SsrsError::Unsupported(_) => {
            CliError::usage(message)
        }
        SsrsError::NotFound { .. } => CliError::not_found(message),
        SsrsError::InsecureAuth { .. } => CliError::policy(
            message,
            Some("save the server with --allow-http-sign-in if you accept that".into()),
        ),
        SsrsError::Connection(_) | SsrsError::Unauthorized(_) | SsrsError::Forbidden(_) => {
            CliError::connection(message)
        }
        SsrsError::Cancelled => CliError::cancelled(message),
        SsrsError::Io(_) => CliError::io(message),
        _ => CliError::internal(message),
    }
}
