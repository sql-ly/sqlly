//! `sqlly-cli dacpac …`, `bacpac …` and `databases list`: the DACPAC service
//! the app uses (`sqlly_services::dacpac`), with the same options, publish
//! profiles, change keys and safety rules.
//!
//! Passwords come from the saved connection's keyring entry, never from the
//! command line. Writing commands (`dacpac publish`, `bacpac import`) are
//! refused on production connections, like `run-file`, and a destructive
//! publish needs `--allow-destructive`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use clap::{Args, Subcommand};
use serde_json::{Value, json};
use sqlly_core::{CellValue, ConnectionProfile, ResultColumn};
use sqlly_lang::DisplayMessage;
use sqlly_services::dacpac::components;
use sqlly_services::dacpac::profiles::{self, ProfileLibrary, PublishProfile, TargetServer};
use sqlly_services::dacpac::{
    BacpacExportOptions, BacpacImportOptions, CancelFlag, ComparisonTarget, DacpacError,
    DacpacErrorKind, DacpacProgress, DacpacService, DatabaseRef, DeployOptions, ExtractOptions,
    MessageSeverity, PackageKind, PlanResult, PublishRequest, TableRows, TargetMode,
};

use crate::agent::connections::{
    apply_database_override, effective_database, is_production, load_store, resolve_connection,
    store_path,
};
use crate::agent::format::{OutputFormat, ResultSet};
use crate::agent::{CliError, ErrorBody, ExitCode};

#[derive(Subcommand, Debug, Clone)]
pub enum DatabasesAction {
    /// List the databases on a saved connection.
    List {
        /// Saved connection name or id (see `connections list`).
        connection: String,
        #[arg(long, value_enum, default_value_t = OutputFormat::Table)]
        format: OutputFormat,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum DacpacAction {
    /// Check a DACPAC or BACPAC and list what is in it.
    Inspect {
        /// The .dacpac or .bacpac file.
        file: PathBuf,
    },
    /// Write a database's schema (no rows) to a new DACPAC.
    Extract {
        /// Saved SQL Server connection name or id.
        connection: String,
        /// Database to extract (default: the connection's database).
        #[arg(long)]
        database: Option<String>,
        /// The .dacpac file to write.
        #[arg(long)]
        output: PathBuf,
        /// Replace the file if it exists.
        #[arg(long)]
        overwrite: bool,
        /// Application name stored in the package (default: the database name).
        #[arg(long)]
        app_name: Option<String>,
        /// Version stored in the package, four numbers (default 1.0.0.0).
        #[arg(long, default_value = "1.0.0.0")]
        app_version: String,
        #[arg(long, default_value = "")]
        description: String,
        /// Include permissions.
        #[arg(long)]
        include_permissions: bool,
        /// Include the mapping of users to logins.
        #[arg(long)]
        include_login_mappings: bool,
        /// Leave extended properties out.
        #[arg(long)]
        no_extended_properties: bool,
        /// Include server-level objects (logins, …) as well.
        #[arg(long)]
        include_server_objects: bool,
        /// Skip checking that the written package loads.
        #[arg(long)]
        no_verify: bool,
        /// Also store these tables' rows (`schema.table`), for reference data. Repeatable.
        #[arg(long = "table", conflicts_with = "all_table_data")]
        tables: Vec<String>,
        /// Also store every table's rows. For a whole database with its rows, use `bacpac export`.
        #[arg(long)]
        all_table_data: bool,
    },
    /// List the differences between a DACPAC and a database or another DACPAC.
    Compare {
        /// The source .dacpac.
        file: PathBuf,
        #[command(flatten)]
        target: TargetArgs,
        #[command(flatten)]
        deploy: DeployArgs,
        #[arg(long, value_enum, default_value_t = OutputFormat::Table)]
        format: OutputFormat,
    },
    /// Write the script a publish would run, without changing anything.
    Script {
        /// The .dacpac to deploy.
        file: PathBuf,
        #[command(flatten)]
        target: TargetArgs,
        /// With --target-package: the database name the script is written for.
        #[arg(long)]
        script_database: Option<String>,
        /// Script the creation of a new database instead of an update.
        #[arg(long)]
        new_database: bool,
        #[command(flatten)]
        selection: SelectionArgs,
        #[command(flatten)]
        deploy: DeployArgs,
        /// Write the script to this file instead of standard output.
        #[arg(long)]
        output: Option<PathBuf>,
        /// Replace --output if it exists.
        #[arg(long)]
        overwrite: bool,
    },
    /// Deploy a DACPAC to a database (plans first; see --allow-destructive).
    Publish {
        /// The .dacpac to deploy.
        file: PathBuf,
        /// Saved SQL Server connection name or id.
        #[arg(long)]
        connection: String,
        /// Target database (default: the profile's, then the connection's).
        #[arg(long)]
        database: Option<String>,
        /// Create the database; refused if it exists.
        #[arg(long)]
        new_database: bool,
        #[command(flatten)]
        selection: SelectionArgs,
        #[command(flatten)]
        deploy: DeployArgs,
        /// Allow a plan that drops objects or may lose data.
        #[arg(long)]
        allow_destructive: bool,
        /// Refuse unless the plan is the one `dacpac script` reported with this fingerprint.
        #[arg(long)]
        expect_fingerprint: Option<String>,
    },
    /// Manage saved publish profiles (`.publish.xml`, compatible with SSDT and SqlPackage).
    Profiles {
        #[command(subcommand)]
        action: ProfilesAction,
    },
    /// Microsoft's DacFx and .NET runtime, which SQLLY may not ship: show, download or remove them.
    Components {
        #[command(subcommand)]
        action: ComponentsAction,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum ComponentsAction {
    /// Show what is installed and what is missing.
    Status,
    /// Download DacFx (from NuGet) and, if needed, the .NET runtime (from Microsoft).
    Install {
        /// Agree to Microsoft's licence terms for DacFx and .NET and allow the download.
        #[arg(long)]
        accept_license: bool,
    },
    /// Delete everything SQLLY downloaded for DACPAC.
    Remove {
        /// Confirm the removal.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum ProfilesAction {
    /// List saved publish profiles.
    List,
    /// Show a profile's options and variables.
    Show {
        /// Profile name, or a path to a .publish.xml file.
        profile: String,
    },
    /// Save a profile from options (replacing one needs --replace). Never stores a password.
    Save {
        /// Profile name.
        name: String,
        /// Start from this profile (name or path) instead of the defaults.
        #[arg(long)]
        from: Option<String>,
        /// Tie the profile to this saved connection's server.
        #[arg(long)]
        connection: Option<String>,
        /// Tie the profile to this database.
        #[arg(long)]
        database: Option<String>,
        /// Publish option by its DacFx name, e.g. `DropObjectsNotInSource=true`. Repeatable.
        #[arg(long = "option", value_name = "NAME=true|false")]
        options: Vec<String>,
        /// SQLCMD variable value, `NAME=VALUE`. Repeatable. Secret-like names are not saved.
        #[arg(long = "var", value_name = "NAME=VALUE")]
        variables: Vec<String>,
        #[arg(long)]
        replace: bool,
    },
    /// Delete a saved profile.
    Delete {
        name: String,
        /// Confirm the deletion.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum BacpacAction {
    /// Write a database's schema and rows to a new BACPAC.
    Export {
        /// Saved SQL Server connection name or id.
        connection: String,
        /// Database to export (default: the connection's database).
        #[arg(long)]
        database: Option<String>,
        /// The .bacpac file to write.
        #[arg(long)]
        output: PathBuf,
        /// Replace the file if it exists.
        #[arg(long)]
        overwrite: bool,
        /// Export only these tables' rows (`schema.table`). Repeatable.
        #[arg(long = "table")]
        tables: Vec<String>,
        /// Skip checking that the written package loads.
        #[arg(long)]
        no_verify: bool,
    },
    /// Create a new database from a BACPAC (refused if the database exists).
    Import {
        /// The .bacpac file.
        file: PathBuf,
        /// Saved SQL Server connection name or id.
        #[arg(long)]
        connection: String,
        /// Name of the new database.
        #[arg(long)]
        database: String,
        /// Keep indexes enabled while rows load (slower for large tables).
        #[arg(long)]
        keep_indexes: bool,
    },
    /// Check a BACPAC and list its tables and sizes.
    Inspect { file: PathBuf },
}

/// What a package is compared with or deployed to.
#[derive(Args, Debug, Clone, Default)]
pub struct TargetArgs {
    /// Saved SQL Server connection name or id.
    #[arg(long, conflicts_with = "target_package")]
    pub connection: Option<String>,
    /// Target database (default: the profile's, then the connection's).
    #[arg(long)]
    pub database: Option<String>,
    /// Compare with another .dacpac instead of a database.
    #[arg(long)]
    pub target_package: Option<PathBuf>,
}

/// Publish options: a saved profile, then single options on top.
#[derive(Args, Debug, Clone, Default)]
pub struct DeployArgs {
    /// Publish profile name (see `dacpac profiles list`) or path to a .publish.xml.
    #[arg(long)]
    pub profile: Option<String>,
    /// Publish option by its DacFx name, e.g. `BlockOnPossibleDataLoss=false`. Repeatable.
    #[arg(long = "option", value_name = "NAME=true|false")]
    pub options: Vec<String>,
    /// SQLCMD variable of the package, `NAME=VALUE`. Repeatable.
    #[arg(long = "var", value_name = "NAME=VALUE")]
    pub variables: Vec<String>,
    /// SQLCMD variable read from an environment variable, `NAME=ENV_VAR`, for secrets. Repeatable.
    #[arg(long = "var-from-env", value_name = "NAME=ENV_VAR")]
    pub variables_from_env: Vec<String>,
}

/// Which differences to leave out, by the `key` `dacpac compare` prints.
#[derive(Args, Debug, Clone, Default)]
pub struct SelectionArgs {
    /// Leave out the change with this key. Repeatable.
    #[arg(long = "exclude", value_name = "KEY")]
    pub excluded: Vec<String>,
    /// Leave out the changes whose keys are listed in this file, one per line.
    #[arg(long)]
    pub exclude_file: Option<PathBuf>,
}

pub async fn dispatch_databases(action: &DatabasesAction, json: bool) -> ExitCode {
    match action {
        DatabasesAction::List { connection, format } => {
            let result = list_databases(connection, *format).await;
            match result {
                Ok((text, data)) => crate::agent::emit(json, Some(text), Ok(data)),
                Err(err) => crate::agent::emit(json, None, Err(err)),
            }
        }
    }
}

async fn list_databases(
    connection: &str,
    format: OutputFormat,
) -> Result<(String, Value), CliError> {
    let store = load_store(&store_path())?;
    let profile = resolve_connection(&store, connection)?;
    let services = sqlly_services::Services::new();
    let databases = services.connections.list_databases(&profile).await?;
    let rows = databases
        .iter()
        .map(|db| {
            vec![
                db.name.clone(),
                db.state.clone(),
                db.compatibility_level
                    .map(|level| level.to_string())
                    .unwrap_or_default(),
            ]
        })
        .collect();
    let text = table(format, &["name", "state", "compatibility_level"], rows);
    let data = json!(
        databases
            .iter()
            .map(|db| json!({
                "name": db.name,
                "state": db.state,
                "compatibility_level": db.compatibility_level,
            }))
            .collect::<Vec<_>>()
    );
    Ok((text, data))
}

pub async fn dispatch_dacpac(action: &DacpacAction, json: bool) -> ExitCode {
    let cancel = cancel_on_ctrl_c();
    let result = match action {
        DacpacAction::Inspect { file } => inspect(file, &cancel).await,
        DacpacAction::Extract {
            connection,
            database,
            output,
            overwrite,
            app_name,
            app_version,
            description,
            include_permissions,
            include_login_mappings,
            no_extended_properties,
            include_server_objects,
            no_verify,
            tables,
            all_table_data,
        } => {
            async {
                let (_, profile) = connection_profile(connection, false)?;
                let database = database_or_default(&profile, database.clone())?;
                let mut options = ExtractOptions::to_file(output.clone());
                options.overwrite = *overwrite;
                options.application_name = app_name.clone().unwrap_or_else(|| database.clone());
                options.application_version = app_version.clone();
                options.description = description.clone();
                options.include_permissions = *include_permissions;
                options.include_login_mappings = *include_login_mappings;
                options.include_extended_properties = !*no_extended_properties;
                options.include_server_objects = *include_server_objects;
                options.verify = !*no_verify;
                options.table_rows = if *all_table_data {
                    TableRows::All
                } else if tables.is_empty() {
                    TableRows::None
                } else {
                    TableRows::Only(tables.clone())
                };
                let service = service()?;
                let target = DatabaseRef {
                    profile: &profile,
                    database: &database,
                };
                let result = service
                    .extract(target, &options, &cancel, &mut report_progress)
                    .await
                    .map_err(dacpac_error)?;
                let text = format!(
                    "Extracted {} to {} ({} objects).",
                    database,
                    result.output.display(),
                    result.package.objects.len()
                );
                Ok((text, json!(result)))
            }
            .await
        }
        DacpacAction::Compare {
            file,
            target,
            deploy,
            format,
        } => compare(file, target, deploy, *format, &cancel).await,
        DacpacAction::Script {
            file,
            target,
            script_database,
            new_database,
            selection,
            deploy,
            output,
            overwrite,
        } => {
            script(
                file,
                target,
                script_database.as_deref(),
                *new_database,
                selection,
                deploy,
                output.as_deref(),
                *overwrite,
                &cancel,
            )
            .await
        }
        DacpacAction::Publish {
            file,
            connection,
            database,
            new_database,
            selection,
            deploy,
            allow_destructive,
            expect_fingerprint,
        } => {
            publish(
                file,
                connection,
                database.clone(),
                *new_database,
                selection,
                deploy,
                *allow_destructive,
                expect_fingerprint.as_deref(),
                &cancel,
            )
            .await
        }
        DacpacAction::Profiles { action } => profiles_command(action),
        DacpacAction::Components { action } => components_command(action, &cancel).await,
    };
    finish(json, result)
}

pub async fn dispatch_bacpac(action: &BacpacAction, json: bool) -> ExitCode {
    let cancel = cancel_on_ctrl_c();
    let result = match action {
        BacpacAction::Inspect { file } => inspect(file, &cancel).await,
        BacpacAction::Export {
            connection,
            database,
            output,
            overwrite,
            tables,
            no_verify,
        } => {
            async {
                let (_, profile) = connection_profile(connection, false)?;
                let database = database_or_default(&profile, database.clone())?;
                let mut options = BacpacExportOptions::to_file(output.clone());
                options.overwrite = *overwrite;
                options.tables = tables.clone();
                options.verify = !*no_verify;
                eprintln!(
                    "bacpac: rows are read table by table while the database stays online; stop writes to it for a consistent copy"
                );
                let service = service()?;
                let target = DatabaseRef {
                    profile: &profile,
                    database: &database,
                };
                let result = service
                    .export_bacpac(target, &options, &cancel, &mut report_progress)
                    .await
                    .map_err(dacpac_error)?;
                let text = format!(
                    "Exported {} to {} ({} tables, {} rows).",
                    database,
                    result.output.display(),
                    result.package.data.len(),
                    result.package.row_count.unwrap_or_default()
                );
                Ok((text, json!(result)))
            }
            .await
        }
        BacpacAction::Import {
            file,
            connection,
            database,
            keep_indexes,
        } => {
            async {
                let (_, profile) = connection_profile(connection, true)?;
                let service = service()?;
                let info = service.inspect(file, &cancel).await.map_err(dacpac_error)?;
                if info.kind != PackageKind::Bacpac {
                    return Err(CliError::usage(format!(
                        "{} is a DACPAC (schema only); import takes a BACPAC. Use `dacpac publish --new-database` for a DACPAC",
                        file.display()
                    )));
                }
                let options = BacpacImportOptions {
                    disable_indexes_while_loading: !*keep_indexes,
                };
                let target = DatabaseRef {
                    profile: &profile,
                    database,
                };
                let result = service
                    .import_bacpac(file, target, &options, &cancel, &mut report_progress)
                    .await
                    .map_err(dacpac_error)?;
                let text = format!(
                    "Created {} from {} ({} tables).",
                    result.database,
                    file.display(),
                    result.tables.len()
                );
                Ok((text, json!(result)))
            }
            .await
        }
    };
    finish(json, result)
}

async fn inspect(file: &Path, cancel: &CancelFlag) -> Result<(String, Value), CliError> {
    let info = service()?
        .inspect(file, cancel)
        .await
        .map_err(dacpac_error)?;
    let kind = match info.kind {
        PackageKind::Dacpac => "DACPAC (schema only)",
        PackageKind::Bacpac => "BACPAC (schema and table rows)",
    };
    let mut lines = vec![
        format!("{}: {kind}", file.display()),
        format!("name: {} {}", info.name, info.version),
        format!("platform: {}", info.target_platform),
    ];
    if let Some(collation) = &info.collation {
        lines.push(format!("collation: {collation}"));
    }
    lines.push(format!("objects: {}", info.objects.len()));
    if info.kind == PackageKind::Bacpac {
        lines.push(format!(
            "tables with rows: {}, rows: {}",
            info.data.len(),
            info.row_count.unwrap_or_default()
        ));
    }
    if !info.variables.is_empty() {
        lines.push(format!("SQLCMD variables: {}", info.variables.join(", ")));
    }
    if info.has_pre_deploy_script || info.has_post_deploy_script {
        lines.push("runs its own pre/post-deployment scripts on publish".into());
    }
    Ok((lines.join("\n"), json!(info)))
}

async fn compare(
    file: &Path,
    target: &TargetArgs,
    deploy: &DeployArgs,
    format: OutputFormat,
    cancel: &CancelFlag,
) -> Result<(String, Value), CliError> {
    let (options, profile_database) = deploy_options(deploy, None)?;
    require_target(target)?;
    let service = service()?;
    let result = match &target.target_package {
        Some(other) => service
            .compare(
                file,
                ComparisonTarget::Package(other),
                &options,
                cancel,
                &mut report_progress,
            )
            .await
            .map_err(dacpac_error)?,
        None => {
            let connection = target.connection.as_deref().ok_or_else(|| {
                CliError::usage("give --connection (and --database) or --target-package")
            })?;
            let (_, profile) = connection_profile(connection, false)?;
            let database =
                database_or_default(&profile, target.database.clone().or(profile_database))?;
            service
                .compare(
                    file,
                    ComparisonTarget::Database(DatabaseRef {
                        profile: &profile,
                        database: &database,
                    }),
                    &options,
                    cancel,
                    &mut report_progress,
                )
                .await
                .map_err(dacpac_error)?
        }
    };
    let rows = result
        .differences
        .iter()
        .map(|difference| {
            vec![
                format!("{:?}", difference.action).to_lowercase(),
                difference.object_type.clone(),
                difference.name.clone(),
                difference.key.clone(),
            ]
        })
        .collect();
    let text = if result.equal {
        "No differences.".to_string()
    } else {
        table(format, &["action", "type", "name", "key"], rows)
    };
    Ok((text, json!(result)))
}

#[allow(clippy::too_many_arguments)]
async fn script(
    file: &Path,
    target: &TargetArgs,
    script_database: Option<&str>,
    new_database: bool,
    selection: &SelectionArgs,
    deploy: &DeployArgs,
    output: Option<&Path>,
    overwrite: bool,
    cancel: &CancelFlag,
) -> Result<(String, Value), CliError> {
    if let Some(output) = output
        && output.exists()
        && !overwrite
    {
        return Err(CliError::io(format!(
            "{} exists; add --overwrite to replace it",
            output.display()
        )));
    }
    let (options, profile_database) = deploy_options(deploy, None)?;
    let excluded = excluded_keys(selection)?;
    require_target(target)?;
    if new_database && target.target_package.is_some() {
        return Err(CliError::usage(
            "--new-database scripts against a server; leave out --target-package",
        ));
    }
    let service = service()?;
    let plan = match &target.target_package {
        Some(other) => {
            let database = script_database
                .map(str::to_string)
                .or(profile_database)
                .ok_or_else(|| {
                    CliError::usage(
                        "with --target-package, name the database with --script-database",
                    )
                })?;
            service
                .plan_between_packages(
                    file,
                    other,
                    &database,
                    &options,
                    excluded.as_deref(),
                    cancel,
                    &mut report_progress,
                )
                .await
                .map_err(dacpac_error)?
        }
        None => {
            let connection = target.connection.as_deref().ok_or_else(|| {
                CliError::usage("give --connection (and --database) or --target-package")
            })?;
            let (_, profile) = connection_profile(connection, false)?;
            let database =
                database_or_default(&profile, target.database.clone().or(profile_database))?;
            service
                .plan(
                    file,
                    DatabaseRef {
                        profile: &profile,
                        database: &database,
                    },
                    mode(new_database),
                    &options,
                    excluded.as_deref(),
                    cancel,
                    &mut report_progress,
                )
                .await
                .map_err(dacpac_error)?
        }
    };
    refuse_blocked(&plan)?;
    warn_partial(&plan);
    let mut data = plan_json(&plan);
    let secret_names: Vec<String> = parse_pairs(&deploy.variables_from_env, "--var-from-env")?
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    let script = withhold_variables(&plan.script, &secret_names);
    let text = match output {
        Some(output) => {
            crate::fs_atomic::write_bytes_atomic(output, script.as_bytes()).map_err(|err| {
                CliError::io(format!("could not write {}: {err}", output.display()))
            })?;
            data["output"] = json!(output.display().to_string());
            format!(
                "Wrote {} ({} changes, fingerprint {}).",
                output.display(),
                plan.operations.len(),
                plan.fingerprint
            )
        }
        None => {
            data["script"] = json!(script);
            eprintln!(
                "dacpac: {} changes, fingerprint {}",
                plan.operations.len(),
                plan.fingerprint
            );
            script
        }
    };
    for risk in plan.destructive_risks() {
        eprintln!("warning: {}", risk_line(risk));
    }
    Ok((text, data))
}

#[allow(clippy::too_many_arguments)]
async fn publish(
    file: &Path,
    connection: &str,
    database: Option<String>,
    new_database: bool,
    selection: &SelectionArgs,
    deploy: &DeployArgs,
    allow_destructive: bool,
    expect_fingerprint: Option<&str>,
    cancel: &CancelFlag,
) -> Result<(String, Value), CliError> {
    let (_, profile) = connection_profile(connection, true)?;
    let (options, profile_database) = deploy_options(deploy, Some(&profile))?;
    let database = database_or_default(&profile, database.or(profile_database))?;
    let excluded = excluded_keys(selection)?;
    let target_mode = mode(new_database);
    let service = service()?;
    let target = DatabaseRef {
        profile: &profile,
        database: &database,
    };
    let plan = service
        .plan(
            file,
            target,
            target_mode,
            &options,
            excluded.as_deref(),
            cancel,
            &mut report_progress,
        )
        .await
        .map_err(dacpac_error)?;
    refuse_blocked(&plan)?;
    warn_partial(&plan);
    if let Some(expected) = expect_fingerprint
        && !expected.trim().eq_ignore_ascii_case(&plan.fingerprint)
    {
        return Err(CliError::policy(
            format!(
                "the plan is not the reviewed one: its fingerprint is {}, not {}",
                plan.fingerprint,
                expected.trim()
            ),
            Some(
                "the database or the package changed since `dacpac script`; review the new script"
                    .into(),
            ),
        ));
    }
    if plan.is_destructive() && !allow_destructive {
        let risks: Vec<String> = plan.destructive_risks().map(risk_line).collect();
        return Err(CliError::policy(
            format!(
                "the plan drops objects or may lose data:\n  {}",
                risks.join("\n  ")
            ),
            Some("review it with `dacpac script`, then add --allow-destructive".into()),
        ));
    }
    if target_mode == TargetMode::UpdateExisting && plan.is_empty() {
        return Ok((
            format!(
                "{database} already matches {}; nothing to publish.",
                file.display()
            ),
            json!({ "database": database, "changed": false, "plan": plan_json(&plan) }),
        ));
    }
    let result = service
        .publish(
            PublishRequest {
                package: file,
                target,
                mode: target_mode,
                options: &options,
                excluded: excluded.as_deref(),
                reviewed: Some(&plan),
                destructive_confirmed: allow_destructive,
            },
            cancel,
            &mut report_progress,
        )
        .await
        .map_err(dacpac_error)?;
    let text = format!(
        "Published {} to {} ({} changes{}).",
        file.display(),
        database,
        result.plan.operations.len(),
        if result.created_database {
            ", database created"
        } else {
            ""
        }
    );
    Ok((
        text,
        json!({
            "database": database,
            "changed": true,
            "createdDatabase": result.created_database,
            "plan": plan_json(&result.plan),
        }),
    ))
}

/// Links shown before anything of Microsoft's is downloaded.
const DACFX_LICENSE_URL: &str = "https://www.nuget.org/packages/Microsoft.SqlServer.DacFx/";
const DOTNET_LICENSE_URL: &str = "https://github.com/dotnet/runtime/blob/main/LICENSE.TXT";

fn components_json(status: &components::ComponentStatus) -> Value {
    let manifest = status.manifest.as_ref();
    json!({
        "ready": status.ready(),
        "helper": manifest.map(|m| m.helper.display().to_string())
            .or_else(|| status.self_contained.as_ref().map(|p| p.display().to_string())),
        "dacfx_version": manifest.and_then(|m| m.dacfx_version()),
        "runtime_major": manifest.map(|m| m.runtime_major),
        "runtime": status.runtime.as_ref().map(|r| json!({
            "dotnet": r.dotnet.display().to_string(),
            "version": r.version,
            "source": match r.source {
                components::RuntimeSource::System => "system",
                components::RuntimeSource::Downloaded => "downloaded",
                components::RuntimeSource::Custom => "custom",
            },
        })),
        "missing_packages": status.missing_packages.iter().map(|p| p.label()).collect::<Vec<_>>(),
        "folder": status.folder.display().to_string(),
        "consented": status.consented,
    })
}

fn components_text(status: &components::ComponentStatus) -> String {
    if status.manifest.is_none() && status.self_contained.is_none() {
        return "This copy of SQLLY has no DACPAC helper.".into();
    }
    if status.ready() {
        let runtime = status
            .runtime
            .as_ref()
            .map(|r| format!(" with .NET {} ({})", r.version, r.dotnet.display()))
            .unwrap_or_default();
        return format!("DACPAC components are installed{runtime}.");
    }
    let mut lines = vec!["DACPAC components are not installed yet.".to_string()];
    if status.runtime.is_none() {
        let major = status.manifest.as_ref().map_or(10, |m| m.runtime_major);
        lines.push(format!("  missing: .NET {major} runtime"));
    }
    if !status.missing_packages.is_empty() {
        lines.push(format!(
            "  missing: {} NuGet packages (DacFx and its dependencies)",
            status.missing_packages.len()
        ));
    }
    lines.push("Run `sqlly-cli dacpac components install --accept-license`.".into());
    lines.join("\n")
}

async fn components_command(
    action: &ComponentsAction,
    cancel: &CancelFlag,
) -> Result<(String, Value), CliError> {
    let mut settings = components::DacpacSettings::load();
    match action {
        ComponentsAction::Status => {
            let status = components::status(&settings);
            Ok((components_text(&status), components_json(&status)))
        }
        ComponentsAction::Install { accept_license } => {
            if !accept_license && settings.consent.is_none() {
                return Err(CliError::usage(format!(
                    "SQLLY is not allowed to ship Microsoft's DacFx and .NET runtime, but it can download them for you from NuGet and Microsoft. Review the terms ({DACFX_LICENSE_URL} and {DOTNET_LICENSE_URL}) and run again with --accept-license."
                )));
            }
            if settings.consent.is_none() {
                settings.accept(env!("CARGO_PKG_VERSION"));
                settings.save().map_err(|error| {
                    CliError::from(anyhow::anyhow!(
                        "could not save the DACPAC settings: {error}"
                    ))
                })?;
            }
            let mut last = String::new();
            let status = components::install(&settings, cancel, &mut |progress| {
                let label = match &progress.step {
                    components::InstallStep::Runtime { version } => format!(".NET {version}"),
                    components::InstallStep::Package { label } => label.clone(),
                    components::InstallStep::Unpacking { label } => format!("unpacking {label}"),
                    components::InstallStep::Cleaning => "removing old versions".into(),
                };
                if label != last {
                    eprintln!("dacpac: [{}/{}] {label}", progress.item, progress.items);
                    last = label;
                }
            })
            .await
            .map_err(dacpac_error)?;
            Ok((components_text(&status), components_json(&status)))
        }
        ComponentsAction::Remove { yes } => {
            if !yes {
                return Err(CliError::usage(
                    "this deletes the downloaded DacFx packages and .NET runtime; add --yes",
                ));
            }
            components::remove_downloads(&settings).map_err(|error| {
                CliError::from(anyhow::anyhow!("could not remove the components: {error}"))
            })?;
            let status = components::status(&settings);
            Ok((
                "Removed the downloaded DACPAC components.".into(),
                components_json(&status),
            ))
        }
    }
}

fn profiles_command(action: &ProfilesAction) -> Result<(String, Value), CliError> {
    let library = ProfileLibrary::standard();
    match action {
        ProfilesAction::List => {
            let mut rows = Vec::new();
            let mut data = Vec::new();
            for (name, profile) in library.list() {
                match profile {
                    Ok(profile) => {
                        let server = profile
                            .target_server
                            .as_ref()
                            .map(server_text)
                            .unwrap_or_default();
                        let database = profile.target_database.clone().unwrap_or_default();
                        rows.push(vec![
                            name.clone(),
                            server.clone(),
                            database.clone(),
                            String::new(),
                        ]);
                        data.push(json!({ "name": name, "server": server, "database": database }));
                    }
                    Err(error) => {
                        let problem = english(&error.message);
                        rows.push(vec![
                            name.clone(),
                            String::new(),
                            String::new(),
                            problem.clone(),
                        ]);
                        data.push(json!({ "name": name, "error": problem }));
                    }
                }
            }
            let text = if rows.is_empty() {
                format!("No publish profiles in {}.", library.folder().display())
            } else {
                table(
                    OutputFormat::Table,
                    &["name", "server", "database", "problem"],
                    rows,
                )
            };
            Ok((
                text,
                json!({ "folder": library.folder(), "profiles": data }),
            ))
        }
        ProfilesAction::Show { profile } => {
            let loaded = library.load(profile).map_err(dacpac_error)?;
            let options: BTreeMap<_, _> = profiles::option_values(&loaded.options)
                .into_iter()
                .collect();
            let mut lines = vec![format!("profile: {}", loaded.name)];
            if let Some(server) = &loaded.target_server {
                lines.push(format!("server: {}", server_text(server)));
            }
            if let Some(database) = &loaded.target_database {
                lines.push(format!("database: {database}"));
            }
            for (name, on) in &options {
                lines.push(format!("{name} = {on}"));
            }
            for (name, value) in &loaded.options.variables {
                lines.push(format!("$({name}) = {value}"));
            }
            for (name, value) in &loaded.unsupported {
                lines.push(format!("not used by SQLLY: {name} = {value}"));
            }
            if loaded.had_credentials {
                lines.push("the file holds a password, which SQLLY ignores".into());
            }
            Ok((
                lines.join("\n"),
                json!({
                    "name": loaded.name,
                    "server": loaded.target_server.as_ref().map(server_text),
                    "database": loaded.target_database,
                    "options": options,
                    "variables": loaded.options.variables,
                    "unsupported": loaded.unsupported.iter().map(|(k, v)| json!({ "name": k, "value": v })).collect::<Vec<_>>(),
                    "hadCredentials": loaded.had_credentials,
                }),
            ))
        }
        ProfilesAction::Save {
            name,
            from,
            connection,
            database,
            options,
            variables,
            replace,
        } => {
            let mut profile = match from {
                Some(from) => {
                    let mut base = library.load(from).map_err(dacpac_error)?;
                    base.name = name.clone();
                    base
                }
                None => PublishProfile::new(name, DeployOptions::default()),
            };
            apply_options(&mut profile.options, options)?;
            for (key, value) in parse_pairs(variables, "--var")? {
                profile.options.variables.insert(key, value);
            }
            if let Some(connection) = connection {
                let (_, saved) = connection_profile(connection, false)?;
                profile.target_server = Some(TargetServer::of(&saved));
            }
            if let Some(database) = database {
                profile.target_database = Some(database.clone());
            }
            let report = library.save(&profile, *replace).map_err(|error| {
                if error.kind == DacpacErrorKind::OutputExists {
                    CliError::io(format!(
                        "a profile named {name} exists; add --replace to replace it"
                    ))
                } else {
                    dacpac_error(error)
                }
            })?;
            let path = library.path_of(name).map_err(dacpac_error)?;
            let mut text = format!("Saved {}.", path.display());
            if !report.withheld_variables.is_empty() {
                text.push_str(&format!(
                    "\nNot saved, as they look like secrets: {}",
                    report.withheld_variables.join(", ")
                ));
            }
            Ok((
                text,
                json!({ "path": path, "withheldVariables": report.withheld_variables }),
            ))
        }
        ProfilesAction::Delete { name, yes } => {
            if !*yes {
                return Err(CliError::usage(format!(
                    "add --yes to delete the publish profile {name}"
                )));
            }
            library.delete(name).map_err(dacpac_error)?;
            Ok((format!("Deleted {name}."), json!({ "deleted": name })))
        }
    }
}

/// The publish options: the profile's, then `--option` and the variables on
/// top. Also the profile's database, used when the command names none.
fn deploy_options(
    deploy: &DeployArgs,
    connection: Option<&ConnectionProfile>,
) -> Result<(DeployOptions, Option<String>), CliError> {
    let mut options = DeployOptions::default();
    let mut database = None;
    if let Some(name) = &deploy.profile {
        let profile = ProfileLibrary::standard()
            .load(name)
            .map_err(dacpac_error)?;
        if profile.had_credentials {
            eprintln!(
                "warning: the profile holds a password; SQLLY ignores it and uses the saved connection"
            );
        }
        for (key, _) in &profile.unsupported {
            eprintln!("warning: the profile's {key} is not used by SQLLY");
        }
        if let (Some(server), Some(connection)) = (&profile.target_server, connection)
            && !server.matches(connection)
        {
            eprintln!(
                "warning: the profile was saved for {}, not this connection's server",
                server_text(server)
            );
        }
        database = profile.target_database.clone();
        options = profile.options;
    }
    apply_options(&mut options, &deploy.options)?;
    for (key, value) in parse_pairs(&deploy.variables, "--var")? {
        options.variables.insert(key, value);
    }
    for (key, variable) in parse_pairs(&deploy.variables_from_env, "--var-from-env")? {
        let value = std::env::var(&variable).map_err(|_| {
            CliError::usage(format!(
                "--var-from-env {key}: the environment variable {variable} is not set"
            ))
        })?;
        options.variables.insert(key, value);
    }
    Ok((options, database))
}

fn apply_options(options: &mut DeployOptions, pairs: &[String]) -> Result<(), CliError> {
    for (name, value) in parse_pairs(pairs, "--option")? {
        let on = match value.to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" => false,
            _ => {
                return Err(CliError::usage(format!(
                    "--option {name}: {value:?} is not true or false"
                )));
            }
        };
        if !profiles::set_option(options, &name, on) {
            let known: Vec<_> = profiles::option_names().collect();
            return Err(CliError::usage(format!(
                "--option {name} is not a publish option SQLLY knows; use one of: {}",
                known.join(", ")
            )));
        }
    }
    Ok(())
}

fn parse_pairs(pairs: &[String], flag: &str) -> Result<Vec<(String, String)>, CliError> {
    pairs
        .iter()
        .map(|pair| {
            let (key, value) = pair
                .split_once('=')
                .ok_or_else(|| CliError::usage(format!("{flag} {pair:?}: expected NAME=VALUE")))?;
            let key = key.trim();
            if key.is_empty() {
                return Err(CliError::usage(format!(
                    "{flag} {pair:?}: the name is empty"
                )));
            }
            Ok((key.to_string(), value.to_string()))
        })
        .collect()
}

/// `None` publishes every change; otherwise the keys to leave out.
fn excluded_keys(selection: &SelectionArgs) -> Result<Option<Vec<String>>, CliError> {
    let mut keys: BTreeSet<String> = selection
        .excluded
        .iter()
        .map(|key| key.trim().to_string())
        .filter(|key| !key.is_empty())
        .collect();
    if let Some(path) = &selection.exclude_file {
        let text = std::fs::read_to_string(path)
            .map_err(|err| CliError::io(format!("could not read {}: {err}", path.display())))?;
        keys.extend(
            text.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty() && !line.starts_with('#'))
                .map(str::to_string),
        );
    }
    Ok((!keys.is_empty()).then(|| keys.into_iter().collect()))
}

fn refuse_blocked(plan: &PlanResult) -> Result<(), CliError> {
    if !plan.is_blocked() {
        return Ok(());
    }
    let lines: Vec<String> = plan
        .conflicts
        .iter()
        .map(|conflict| {
            format!(
                "{} is needed by {}",
                conflict.key,
                conflict.needed_by.join(", ")
            )
        })
        .collect();
    Err(CliError {
        exit: ExitCode::Usage,
        body: ErrorBody {
            code: "selection_conflict",
            message: format!(
                "changes you kept need changes you left out:\n  {}",
                lines.join("\n  ")
            ),
            hint: Some(
                "stop leaving out those keys, or leave out the changes that need them".into(),
            ),
        },
    })
}

fn warn_partial(plan: &PlanResult) {
    if plan.partial && plan.runs_custom_scripts {
        eprintln!(
            "warning: with changes left out, the package's pre- and post-deployment scripts are not run"
        );
    }
}

/// DacFx writes every SQLCMD variable's value as a `:setvar` line at the top
/// of its script. Values taken from the environment are meant to stay secret,
/// so their lines become comments: whoever runs the script gives them again
/// (`run-file --sqlcmd --var-from-env`).
fn withhold_variables(script: &str, names: &[String]) -> String {
    if names.is_empty() {
        return script.to_string();
    }
    let mut out = String::with_capacity(script.len());
    for raw in script.split_inclusive('\n') {
        let line = raw.trim_end_matches(['\n', '\r']);
        let rest = line.trim_start();
        let name = rest
            .get(..7)
            .filter(|head| head.eq_ignore_ascii_case(":setvar"))
            .and_then(|_| rest[7..].split_whitespace().next());
        match name {
            Some(name) if names.iter().any(|secret| secret.eq_ignore_ascii_case(name)) => {
                out.push_str(&format!(
                    "-- :setvar {name} (value withheld: it came from an environment variable; give it with --var-from-env when running this script)"
                ));
                out.push_str(&raw[line.len()..]);
            }
            _ => out.push_str(raw),
        }
    }
    out
}

fn plan_json(plan: &PlanResult) -> Value {
    json!({
        "fingerprint": plan.fingerprint,
        "destructive": plan.is_destructive(),
        "partial": plan.partial,
        "runsCustomScripts": plan.runs_custom_scripts,
        "operations": plan.operations,
        "risks": plan.risks,
    })
}

fn risk_line(risk: &sqlly_services::dacpac::PlanRisk) -> String {
    let mut line = format!("{:?} {} {}", risk.kind, risk.object_type, risk.name);
    if let Some(detail) = &risk.detail {
        line.push_str(": ");
        line.push_str(detail);
    }
    line
}

fn mode(new_database: bool) -> TargetMode {
    if new_database {
        TargetMode::CreateNew
    } else {
        TargetMode::UpdateExisting
    }
}

/// A saved connection; `writes` refuses production ones.
fn connection_profile(
    name: &str,
    writes: bool,
) -> Result<(crate::agent::connections::StoreFile, ConnectionProfile), CliError> {
    let store = load_store(&store_path())?;
    let profile = resolve_connection(&store, name)?;
    if writes {
        super::connections::refuse_unknown_group(&store, &profile)?;
    }
    if writes && is_production(&store, &profile) {
        return Err(CliError::policy(
            "changing a database is refused on production connections from the CLI",
            Some("use the app's production unlock, or a non-production connection".into()),
        ));
    }
    if writes {
        super::connections::ensure_direct_writes(&store, &profile)?;
    }
    Ok((store, profile))
}

fn database_or_default(
    profile: &ConnectionProfile,
    database: Option<String>,
) -> Result<String, CliError> {
    effective_database(&apply_database_override(profile.clone(), database)?)
}

/// Rejects a missing target as a usage error before `service()`, which fails
/// with a different error when the DACPAC components are not installed.
fn require_target(target: &TargetArgs) -> Result<(), CliError> {
    if target.target_package.is_none() && target.connection.is_none() {
        return Err(CliError::usage(
            "give --connection (and --database) or --target-package",
        ));
    }
    Ok(())
}

fn service() -> Result<DacpacService, CliError> {
    DacpacService::bundled().map_err(dacpac_error)
}

fn cancel_on_ctrl_c() -> CancelFlag {
    let cancel: CancelFlag = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            eprintln!("dacpac: cancelling…");
            flag.store(true, Ordering::Relaxed);
        }
    });
    cancel
}

fn report_progress(progress: DacpacProgress) {
    match progress {
        DacpacProgress::Phase(phase) => eprintln!("dacpac: {phase}"),
        DacpacProgress::Log { severity, text } => match severity {
            MessageSeverity::Error => eprintln!("error: {text}"),
            MessageSeverity::Warning => eprintln!("warning: {text}"),
            _ => {}
        },
    }
}

fn finish(json: bool, result: Result<(String, Value), CliError>) -> ExitCode {
    match result {
        Ok((text, data)) => crate::agent::emit(json, Some(text), Ok(data)),
        Err(err) => crate::agent::emit(json, None, Err(err)),
    }
}

/// The service's errors, with the exit codes the CLI documents.
pub(crate) fn dacpac_error(error: DacpacError) -> CliError {
    let message = english(&error.message);
    let mut hint = (!error.details.is_empty()).then(|| {
        let start = error.details.len().saturating_sub(6);
        error.details[start..].join("\n")
    });
    let (exit, code) = match error.kind {
        DacpacErrorKind::InvalidRequest | DacpacErrorKind::DatabaseExists => {
            (ExitCode::Usage, "usage")
        }
        DacpacErrorKind::FileNotFound
        | DacpacErrorKind::DatabaseNotFound
        | DacpacErrorKind::TableNotFound => (ExitCode::Error, "not_found"),
        DacpacErrorKind::InvalidPackage => (ExitCode::Error, "invalid_package"),
        DacpacErrorKind::OutputExists => {
            hint = Some("add --overwrite to replace it".into());
            (ExitCode::Error, "io")
        }
        DacpacErrorKind::Io => (ExitCode::Error, "io"),
        DacpacErrorKind::Connection | DacpacErrorKind::Login => (ExitCode::Error, "connection"),
        DacpacErrorKind::Permission => (ExitCode::Error, "permission"),
        DacpacErrorKind::IncompatibleObjects | DacpacErrorKind::IncompatiblePlatform => {
            (ExitCode::Error, "incompatible")
        }
        DacpacErrorKind::PlanChanged => {
            hint =
                Some("run `dacpac compare` again; every --exclude key must be one it lists".into());
            (ExitCode::PolicyRefused, "policy_refused")
        }
        DacpacErrorKind::DataLossBlocked | DacpacErrorKind::DestructiveNotConfirmed => {
            (ExitCode::PolicyRefused, "policy_refused")
        }
        DacpacErrorKind::Cancelled => (ExitCode::Cancelled, "cancelled"),
        DacpacErrorKind::ComponentMissing => {
            hint = Some(
                "the standalone sqlly-cli does not carry the DACPAC helper: set SQLLY_DACFX_HOST to sqlly-dacfx.dll inside the SQLLY app (on macOS: SQLLY.app/Contents/Resources/dacfx/sqlly-dacfx.dll), or choose it in Settings ▸ DACPAC".into(),
            );
            (ExitCode::Error, "component_missing")
        }
        DacpacErrorKind::ComponentsNotInstalled => {
            hint = Some("run `sqlly-cli dacpac components install --accept-license`".into());
            (ExitCode::Error, "components_not_installed")
        }
        DacpacErrorKind::DownloadFailed => (ExitCode::Error, "download_failed"),
        DacpacErrorKind::UnsupportedConnection => (ExitCode::Usage, "unsupported_connection"),
        DacpacErrorKind::Failed | DacpacErrorKind::ComponentFailed => (ExitCode::Error, "dacpac"),
    };
    let mut message = message;
    if error.changes_started {
        message.push_str(" The target database may already have been partly changed.");
    }
    CliError {
        exit,
        body: ErrorBody {
            code,
            message,
            hint,
        },
    }
}

/// A keyed message's English text with its arguments in place.
pub(crate) fn english(message: &DisplayMessage) -> String {
    let mut text = message.fallback().to_string();
    for (name, value) in message.arguments() {
        text = text.replace(&format!("{{{name}}}"), value);
    }
    text
}

fn server_text(server: &TargetServer) -> String {
    match server.port {
        Some(port) => format!("{},{port}", server.host),
        None => server.host.clone(),
    }
}

fn table(format: OutputFormat, columns: &[&str], rows: Vec<Vec<String>>) -> String {
    let set = ResultSet {
        columns: columns
            .iter()
            .map(|name| ResultColumn {
                name: (*name).into(),
                data_type: "text".into(),
                nullable: true,
            })
            .collect(),
        rows: rows
            .into_iter()
            .map(|row| row.into_iter().map(CellValue::String).collect())
            .collect(),
        rows_affected: None,
        truncated: false,
    };
    crate::agent::format::render(format, &[set])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_and_variables_stack_on_the_defaults() {
        let deploy = DeployArgs {
            options: vec![
                "DropObjectsNotInSource=true".into(),
                "blockonpossibledataloss=off".into(),
            ],
            variables: vec!["Env=Test".into(), "Empty=".into()],
            ..DeployArgs::default()
        };
        let (options, database) = deploy_options(&deploy, None).expect("options");
        assert!(options.drop_objects_not_in_source);
        assert!(!options.block_on_possible_data_loss);
        assert_eq!(options.variables["Env"], "Test");
        assert_eq!(options.variables["Empty"], "");
        assert_eq!(database, None);
    }

    #[test]
    fn bad_options_are_usage_errors() {
        for bad in [
            "Nope=true",
            "DropObjectsNotInSource=maybe",
            "DropObjectsNotInSource",
        ] {
            let deploy = DeployArgs {
                options: vec![bad.into()],
                ..DeployArgs::default()
            };
            let error = deploy_options(&deploy, None).expect_err(bad);
            assert_eq!(error.exit, ExitCode::Usage, "{bad}");
        }
        let deploy = DeployArgs {
            variables_from_env: vec!["Secret=SQLLY_TEST_SURELY_UNSET_VARIABLE".into()],
            ..DeployArgs::default()
        };
        assert_eq!(
            deploy_options(&deploy, None).expect_err("unset").exit,
            ExitCode::Usage
        );
    }

    #[test]
    fn excluded_keys_come_from_flags_and_a_file() {
        let folder = std::env::temp_dir().join(format!("sqlly-cli-keys-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&folder).expect("mkdir");
        let file = folder.join("keys.txt");
        std::fs::write(&file, "# left out\nDelete|Table|[dbo].[Old]\n\n").expect("write");
        let selection = SelectionArgs {
            excluded: vec!["Add|View|[dbo].[V]".into(), " ".into()],
            exclude_file: Some(file),
        };
        assert_eq!(
            excluded_keys(&selection).expect("keys"),
            Some(vec![
                "Add|View|[dbo].[V]".to_string(),
                "Delete|Table|[dbo].[Old]".to_string()
            ])
        );
        assert_eq!(
            excluded_keys(&SelectionArgs::default()).expect("none"),
            None
        );
        let _ = std::fs::remove_dir_all(folder);
    }

    #[test]
    fn errors_keep_their_meaning_in_exit_codes() {
        let refused = DacpacError {
            kind: DacpacErrorKind::DestructiveNotConfirmed,
            message: DisplayMessage::new("x", "Refused {what}.").with_arg("what", "drop"),
            details: vec![],
            changes_started: false,
        };
        let cli = dacpac_error(refused);
        assert_eq!(cli.exit, ExitCode::PolicyRefused);
        assert_eq!(cli.body.message, "Refused drop.");
        let cancelled = DacpacError {
            kind: DacpacErrorKind::Cancelled,
            message: DisplayMessage::raw("Cancelled."),
            details: vec![],
            changes_started: true,
        };
        let cli = dacpac_error(cancelled);
        assert_eq!(cli.exit, ExitCode::Cancelled);
        assert!(cli.body.message.contains("partly changed"));
    }

    #[test]
    fn a_blocked_plan_names_what_is_needed() {
        let plan: PlanResult = serde_json::from_value(json!({
            "script": "",
            "operations": [],
            "risks": [],
            "fingerprint": "f",
            "runsCustomScripts": false,
            "conflicts": [{ "key": "Add|Table|[dbo].[T]", "neededBy": ["Add|View|[dbo].[V]"] }],
            "partial": true,
        }))
        .expect("plan");
        let error = refuse_blocked(&plan).expect_err("blocked");
        assert_eq!(error.body.code, "selection_conflict");
        assert!(
            error
                .body
                .message
                .contains("[dbo].[T] is needed by Add|View|[dbo].[V]")
        );
    }

    #[test]
    fn environment_variable_values_stay_out_of_scripts() {
        let script = ":setvar DatabaseName \"Shop\"\r\n:SETVAR ApiKey \"s3cret\"\r\n:setvar ApiKeyOld \"keep\"\r\nGO\r\n";
        let hidden = withhold_variables(script, &["apikey".to_string()]);
        assert!(!hidden.contains("s3cret"));
        assert!(hidden.contains(":setvar DatabaseName \"Shop\"\r\n"));
        assert!(hidden.contains(":setvar ApiKeyOld \"keep\""));
        assert!(hidden.contains("-- :setvar ApiKey (value withheld"));
        assert_eq!(hidden.lines().count(), script.lines().count());
        assert_eq!(withhold_variables(script, &[]), script);
    }
}
