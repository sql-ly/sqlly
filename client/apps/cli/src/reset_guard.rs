//! While "Clear all data" waits for the next start of the app, a command that
//! saves something in the folders it deletes is refused. Reading goes on, and
//! nothing is deleted here.

use std::path::Path;

use sqlly_services::pending_reset;

use crate::agent::CliError;
use crate::agent::change::{ChangeAction, PeopleAction};
use crate::agent::dacpac::{ComponentsAction, DacpacAction, ProfilesAction};
use crate::agent::notebook::NotebookAction;
use crate::agent::notebook::schedule::ScheduleAction;
use crate::ssrs_cmd::{ServersAction, SsrsAction};
use crate::{Commands, McpSubcommand};

/// Whether a command saves something in SQLLY's own folders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Saves {
    No,
    Yes,
    /// Only while this variable does not name another folder.
    UnlessMovedBy(&'static str),
}

impl Saves {
    fn when(self, saves: bool) -> Self {
        if saves { self } else { Self::No }
    }
}

const NOTEBOOKS: Saves = Saves::UnlessMovedBy("SQLLY_NOTEBOOK_DATA_DIR");
const REPORT_SERVERS: Saves = Saves::UnlessMovedBy("SQLLY_REPORT_SERVERS_DIR");
const CHANGES: Saves = Saves::UnlessMovedBy("SQLLY_CHANGE_HISTORY_DIR");
const LANCE_AUDIT: Saves = Saves::UnlessMovedBy("SQLLY_LANCE_AUDIT_DIR");

pub(crate) fn check(command: &Commands, marker: &Path) -> Result<(), CliError> {
    let saves = match saves(command) {
        Saves::No => false,
        Saves::Yes => true,
        Saves::UnlessMovedBy(name) => std::env::var_os(name).is_none_or(|dir| dir.is_empty()),
    };
    if saves && pending_reset::is_pending(marker) {
        return Err(CliError::reset_pending());
    }
    Ok(())
}

/// Every command is named, so a new one has to be decided here.
fn saves(command: &Commands) -> Saves {
    match command {
        Commands::Notebook { action } => match action {
            NotebookAction::Run(args) => NOTEBOOKS.when(!args.dry_run),
            NotebookAction::Export(_) => NOTEBOOKS,
            NotebookAction::Schedule { action } => match action {
                ScheduleAction::List { .. } => Saves::No,
                ScheduleAction::Add(_)
                | ScheduleAction::Remove { .. }
                | ScheduleAction::RunNow { .. }
                | ScheduleAction::Tick => NOTEBOOKS,
            },
            NotebookAction::Validate(_)
            | NotebookAction::Diff(_)
            | NotebookAction::Cat { .. }
            | NotebookAction::Runs(_) => Saves::No,
        },
        Commands::Change { action } => match action.as_ref() {
            // The history, and what an undo needs.
            ChangeAction::Run { .. } | ChangeAction::Settle { .. } => CHANGES,
            ChangeAction::Identity { name } => CHANGES.when(name.is_some()),
            ChangeAction::People { action } => match action {
                PeopleAction::List => Saves::No,
                PeopleAction::Add { .. } | PeopleAction::Remove { .. } => CHANGES,
            },
            // Requests are files the user names.
            ChangeAction::Preview { .. }
            | ChangeAction::New { .. }
            | ChangeAction::Show { .. }
            | ChangeAction::Verify { .. }
            | ChangeAction::Approve { .. }
            | ChangeAction::Reject { .. }
            | ChangeAction::Undo { .. }
            | ChangeAction::History => Saves::No,
        },
        Commands::Ssrs(args) => match &args.action {
            SsrsAction::Servers { action } => match action {
                ServersAction::List | ServersAction::Test { .. } => Saves::No,
                ServersAction::Add(_)
                | ServersAction::Remove { .. }
                | ServersAction::Map { .. } => REPORT_SERVERS,
            },
            // The reports lie in our cache folder until the end, also for a plan.
            SsrsAction::Copy { .. } | SsrsAction::Import { .. } | SsrsAction::Deploy { .. } => {
                REPORT_SERVERS
            }
            SsrsAction::Inventory { .. }
            | SsrsAction::Impact { .. }
            | SsrsAction::Export { .. }
            | SsrsAction::Compare { .. }
            | SsrsAction::Usage { .. }
            | SsrsAction::Readiness { .. } => Saves::No,
        },
        Commands::Dacpac { action } => match action {
            DacpacAction::Profiles { action } => match action {
                ProfilesAction::List | ProfilesAction::Show { .. } => Saves::No,
                ProfilesAction::Save { .. } | ProfilesAction::Delete { .. } => Saves::Yes,
            },
            DacpacAction::Components { action } => match action {
                ComponentsAction::Status => Saves::No,
                ComponentsAction::Install { .. } | ComponentsAction::Remove { .. } => Saves::Yes,
            },
            DacpacAction::Inspect { .. }
            | DacpacAction::Extract { .. }
            | DacpacAction::Compare { .. }
            | DacpacAction::Script { .. }
            | DacpacAction::Publish { .. } => Saves::No,
        },
        Commands::Workbench(command) => Saves::Yes.when(command.saves()),
        Commands::Ingest(args) => LANCE_AUDIT.when(args.write),
        Commands::QueryLegacy(args) => Saves::Yes.when(args.spill),
        Commands::Mcp { action, .. } => match action {
            // Runs the tools, which log every call.
            Some(McpSubcommand::Replay { .. }) => Saves::Yes,
            Some(
                McpSubcommand::Doctor { .. }
                | McpSubcommand::Install { .. }
                | McpSubcommand::Uninstall { .. }
                | McpSubcommand::Repair { .. }
                | McpSubcommand::ExportTrace { .. },
            ) => Saves::No,
            // `serve_mcp` asks itself, because the app serves too.
            None => Saves::No,
        },
        // Started by a bridge that may have no app beside it. What it saves is
        // a log and copies of the schema that are read again.
        Commands::Engine { .. } => Saves::No,
        // These save in files the user names, if at all, or keep copies of the
        // schema or a result that are read again.
        Commands::AccessReview { .. }
        | Commands::Bacpac { .. }
        | Commands::Connections { .. }
        | Commands::Context { .. }
        | Commands::Databases { .. }
        | Commands::Doctor
        | Commands::DumpDatabase { .. }
        | Commands::Fabric(_)
        | Commands::Kusto { .. }
        | Commands::Lance { .. }
        | Commands::MaskedCopy { .. }
        | Commands::MigrateAds(_)
        | Commands::MigrationCheck { .. }
        | Commands::PlsqlDebug(_)
        | Commands::Profiler { .. }
        | Commands::Query { .. }
        | Commands::RestoreFile { .. }
        | Commands::Retrieval { .. }
        | Commands::RunFile { .. }
        | Commands::Schema { .. }
        | Commands::SecuritySim { .. }
        | Commands::Transfer { .. } => Saves::No,
        // Hidden commands for tests.
        Commands::Activity { .. }
        | Commands::Agent { .. }
        | Commands::Azure { .. }
        | Commands::Backup { .. }
        | Commands::CancelTest { .. }
        | Commands::Connect(_)
        | Commands::Connection { .. }
        | Commands::Designer { .. }
        | Commands::DesignerIndex { .. }
        | Commands::DesignerRelationship { .. }
        | Commands::Disconnect(_)
        | Commands::Explorer { .. }
        | Commands::Export { .. }
        | Commands::Import { .. }
        | Commands::Intellisense { .. }
        | Commands::ListDatabases(_)
        | Commands::Logs { .. }
        | Commands::ObjectProperties { .. }
        | Commands::Parameters { .. }
        | Commands::Parse { .. }
        | Commands::Plan { .. }
        | Commands::Preferences { .. }
        | Commands::Profile(_)
        | Commands::QueryStore { .. }
        | Commands::Quote { .. }
        | Commands::Recovery { .. }
        | Commands::RegisteredServers { .. }
        | Commands::Report { .. }
        | Commands::Restore { .. }
        | Commands::ResultPage { .. }
        | Commands::ResultWindow { .. }
        | Commands::RootNodes
        | Commands::Safety { .. }
        | Commands::SchemaCompare { .. }
        | Commands::Security { .. }
        | Commands::ServersExplorer { .. }
        | Commands::ServersExplorerScan { .. }
        | Commands::Table { .. }
        | Commands::Templates { .. }
        | Commands::TestConnection(_)
        | Commands::Xevents { .. } => Saves::No,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(args: &str) -> Commands {
        let args: Vec<&str> = std::iter::once("sqlly-cli")
            .chain(args.split(' '))
            .collect();
        match crate::tests::parse_like_main(&args) {
            Ok(cli) => cli.command,
            Err(error) => panic!("{error}"),
        }
    }

    #[test]
    fn commands_that_save_are_told_apart_from_those_that_read() {
        for (args, expected) in [
            ("notebook run a.sqllynb", NOTEBOOKS),
            ("notebook run a.sqllynb --dry-run", Saves::No),
            ("notebook schedule list", Saves::No),
            ("notebook schedule tick", NOTEBOOKS),
            ("change history", Saves::No),
            ("change run shop a.json", CHANGES),
            ("change identity", Saves::No),
            ("change identity --name Ann", CHANGES),
            ("change people list", Saves::No),
            ("change people remove key", CHANGES),
            ("ssrs servers list", Saves::No),
            ("ssrs servers remove a", REPORT_SERVERS),
            ("dacpac profiles list", Saves::No),
            ("dacpac profiles save a", Saves::Yes),
            ("dacpac components install", Saves::Yes),
            ("ingest --config a.json", Saves::No),
            ("ingest --config a.json --write", LANCE_AUDIT),
            ("connections list", Saves::No),
            ("lint a.sql", Saves::No),
            ("privacy", Saves::No),
            ("privacy --offline on --yes", Saves::Yes),
            ("audit verify", Saves::No),
            ("audit export --format csv --output a.csv", Saves::Yes),
            ("jobs run nightly", Saves::Yes),
            ("doctor", Saves::No),
            ("kusto format --file a.kql", Saves::No),
        ] {
            assert_eq!(saves(&command(args)), expected, "{args}");
        }
    }

    #[test]
    fn only_a_cleanup_that_is_due_refuses_and_the_marker_stays() {
        let temp = tempfile::tempdir().unwrap();
        let marker = pending_reset::marker_in(temp.path());
        let save = command("dacpac profiles save a");
        assert!(check(&save, &marker).is_ok());

        std::fs::write(&marker, pending_reset::PENDING).unwrap();
        let refused = check(&save, &marker).unwrap_err();
        assert_eq!(refused.body.code, "reset_pending");
        assert!(check(&command("dacpac profiles list"), &marker).is_ok());
        assert!(pending_reset::is_pending(&marker));

        std::fs::write(&marker, pending_reset::DONE).unwrap();
        assert!(check(&save, &marker).is_ok());
    }
}
