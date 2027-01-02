//! Commands of the workbench tools, one file each. [`WorkbenchCommand`] is
//! flattened into the top-level command list.

mod agents;
mod api;
mod audit;
mod boards;
mod check;
mod dictionary;
mod drift;
mod jobs;
mod lint;
mod privacy;
mod publish;
mod secrets;
mod spend;
mod staged_import;
mod sync;
mod team;
mod workload;

use crate::agent::ExitCode;
use sqlly_core::release::{Feature, is_released};

/// Boxed: the parser keeps every variant on the stack.
#[derive(Debug, clap::Subcommand)]
pub enum WorkbenchCommand {
    /// Agent keys, scopes and activity for the MCP gateway.
    #[command(hide = !is_released(Feature::AgentHub))]
    Agents(Box<agents::Args>),
    /// Serve the local API for editors and scripts.
    #[command(hide = !is_released(Feature::LocalApi))]
    Api(Box<api::Args>),
    /// Show what SQLly may send off this computer, and to whom.
    #[command(hide = !is_released(Feature::Privacy))]
    Privacy(Box<privacy::Args>),
    /// Verify and export the audit trail.
    #[command(hide = !is_released(Feature::AuditTrail))]
    Audit(Box<audit::Args>),
    /// Check references to secrets in a password manager or vault.
    #[command(hide = !is_released(Feature::Vault))]
    Secrets(Box<secrets::Args>),
    /// Work with a SQLly team server.
    #[command(hide = !is_released(Feature::TeamLibrary))]
    Team(Box<team::Args>),
    /// Copy or sync tables between two databases and prove the result.
    #[command(hide = !is_released(Feature::Sync))]
    Sync(Box<sync::Args>),
    /// Import a file through the staging checks.
    #[command(hide = !is_released(Feature::StagedImport))]
    StagedImport(Box<staged_import::Args>),
    /// Compare a database with its committed baseline.
    #[command(hide = !is_released(Feature::Drift))]
    Drift(Box<drift::Args>),
    /// Check migrations before they run, for use in CI.
    #[command(hide = !is_released(Feature::Drift))]
    Check(Box<check::Args>),
    /// Build and check a data dictionary kept in a repository.
    #[command(hide = !is_released(Feature::Dictionary))]
    Dictionary(Box<dictionary::Args>),
    /// What warehouse queries cost, from the warehouse's own records.
    #[command(hide = !is_released(Feature::Spend))]
    Spend(Box<spend::Args>),
    /// Publish a notebook as a report.
    #[command(hide = !is_released(Feature::Publish))]
    Publish(Box<publish::Args>),
    /// Refresh and export result boards.
    Boards(Box<boards::Args>),
    /// Check and format SQL with the team's style file.
    #[command(hide = !is_released(Feature::StyleRules))]
    Lint(Box<lint::Args>),
    /// Rank statements by the server's own statistics.
    #[command(hide = !is_released(Feature::Workload))]
    Workload(Box<workload::Args>),
    /// Run named jobs now or on a schedule.
    #[command(hide = !is_released(Feature::Jobs))]
    Jobs(Box<jobs::Args>),
}

impl WorkbenchCommand {
    /// Whether this release has the command. `boards` belongs to a feature
    /// that is always there and holds back two of its own subcommands.
    fn is_released(&self) -> bool {
        is_released(match self {
            Self::Boards(_) => return true,
            Self::Audit(_) => Feature::AuditTrail,
            Self::Privacy(_) => Feature::Privacy,
            Self::Agents(_) => Feature::AgentHub,
            Self::Api(_) => Feature::LocalApi,
            Self::Secrets(_) => Feature::Vault,
            Self::Team(_) => Feature::TeamLibrary,
            Self::Sync(_) => Feature::Sync,
            Self::StagedImport(_) => Feature::StagedImport,
            Self::Drift(_) | Self::Check(_) => Feature::Drift,
            Self::Dictionary(_) => Feature::Dictionary,
            Self::Spend(_) => Feature::Spend,
            Self::Publish(_) => Feature::Publish,
            Self::Lint(_) => Feature::StyleRules,
            Self::Workload(_) => Feature::Workload,
            Self::Jobs(_) => Feature::Jobs,
        })
    }

    /// Whether the command may save something in SQLLY's own folders. Those
    /// not told apart further count as saving: they keep a log, a receipt or
    /// a history of what they did.
    pub fn saves(&self) -> bool {
        match self {
            Self::Check(_) | Self::Lint(_) => false,
            Self::Audit(args) => args.saves(),
            Self::Privacy(args) => args.saves(),
            Self::Agents(_)
            | Self::Api(_)
            | Self::Secrets(_)
            | Self::Team(_)
            | Self::Sync(_)
            | Self::StagedImport(_)
            | Self::Drift(_)
            | Self::Dictionary(_)
            | Self::Spend(_)
            | Self::Publish(_)
            | Self::Boards(_)
            | Self::Workload(_)
            | Self::Jobs(_) => true,
        }
    }
}

fn not_yet() -> ExitCode {
    eprintln!("This command is not part of this version of SQLly yet.");
    ExitCode::Usage
}

pub async fn run(command: WorkbenchCommand, json: bool) -> ExitCode {
    if !command.is_released() {
        return not_yet();
    }
    match command {
        WorkbenchCommand::Agents(args) => agents::run(*args, json).await,
        WorkbenchCommand::Api(args) => api::run(*args, json).await,
        WorkbenchCommand::Privacy(args) => privacy::run(*args, json).await,
        WorkbenchCommand::Audit(args) => audit::run(*args, json).await,
        WorkbenchCommand::Secrets(args) => secrets::run(*args, json).await,
        WorkbenchCommand::Team(args) => team::run(*args, json).await,
        WorkbenchCommand::Sync(args) => sync::run(*args, json).await,
        WorkbenchCommand::StagedImport(args) => staged_import::run(*args, json).await,
        WorkbenchCommand::Drift(args) => drift::run(*args, json).await,
        WorkbenchCommand::Check(args) => check::run(*args, json).await,
        WorkbenchCommand::Dictionary(args) => dictionary::run(*args, json).await,
        WorkbenchCommand::Spend(args) => spend::run(*args, json).await,
        WorkbenchCommand::Publish(args) => publish::run(*args, json).await,
        WorkbenchCommand::Boards(args) => boards::run(*args, json).await,
        WorkbenchCommand::Lint(args) => lint::run(*args, json).await,
        WorkbenchCommand::Workload(args) => workload::run(*args, json).await,
        WorkbenchCommand::Jobs(args) => jobs::run(*args, json).await,
    }
}
