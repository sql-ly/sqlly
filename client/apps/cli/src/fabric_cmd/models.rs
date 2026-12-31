//! `sqlly-cli fabric models`: model refreshes, statistics and Direct Lake checks.

use std::path::{Path, PathBuf};

use clap::{Args, Subcommand, ValueEnum};
use sqlly_fabric::ResourceKey;
use sqlly_fabric::bpa::{bpa_to_csv, bpa_to_json, bpa_to_markdown, run_bpa};
use sqlly_fabric::definition::{DecodedDefinition, decode_definition};
use sqlly_fabric::devops::may_have_been_applied;
use sqlly_fabric::direct_lake::{
    audit_direct_lake, direct_lake_to_csv, direct_lake_to_json, direct_lake_to_markdown,
};
use sqlly_fabric::model::{Inventory, Item, ItemType, Workspace};
use sqlly_fabric::models::refreshes::{
    RefreshRequest, RefreshScope, SHARED_DAILY_LIMIT, cancel_plan, counted_last_day, refresh_plan,
    refreshables_to_csv, refreshes_to_csv, refreshes_to_markdown,
};
use sqlly_fabric::models::sample as sample_models;
use sqlly_fabric::models::traits::TableTrait;
use sqlly_fabric::models::vpax::{
    DAX_MODEL_PART, MAX_BIM_BYTES, MODEL_BIM_PART, VpaxModel, definition_from_files,
    parse_dax_model,
};
use sqlly_fabric::plane::Plane;
use sqlly_fabric::rest::{ApiError, FabricClient, Listing};
use sqlly_fabric::tmdl_explorer::parse_semantic_model;
use sqlly_fabric::vertipaq::{
    analyze_vertipaq, parse_vertipaq_dmv_json, vertipaq_to_csv, vertipaq_to_markdown,
};
use sqlly_fabric::workspace_meta::Capacity;
use sqlly_fabric::write_plan::{Confirmation, WritePlan};
use sqlly_services::vpax_package::{PackageError, read_file, read_parts, read_parts_within};

use super::{
    CmdContext, MAX_PART_BYTES, OutputFormat, ReqwestTransport, TokioSleeper, require_token,
};

#[derive(Args, Debug)]
pub struct ModelsArgs {
    /// Power BI access token (scope `https://analysis.windows.net/powerbi/api/.default`).
    /// Defaults to `POWERBI_TOKEN`.
    #[arg(long, global = true)]
    powerbi_token: Option<String>,

    #[command(subcommand)]
    command: ModelsCommand,
}

#[derive(Args, Debug)]
struct ModelRef {
    /// Workspace ID.
    #[arg(long, value_name = "WORKSPACE_ID")]
    workspace: Option<String>,
    /// Semantic model ID.
    #[arg(long, value_name = "MODEL_ID")]
    model: Option<String>,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum ScopeArg {
    Full,
    Automatic,
    DataOnly,
    Calculate,
}

#[derive(Subcommand, Debug)]
enum ModelsCommand {
    /// List a model's refreshes with status, duration, attempts and errors.
    Refreshes(ModelRef),
    /// Start a refresh. Prints what would happen; add `--yes` to start it.
    Refresh {
        #[command(flatten)]
        model: ModelRef,
        /// What to process. Needs Premium or Fabric capacity.
        #[arg(long, value_enum)]
        scope: Option<ScopeArg>,
        /// Refresh only this table (repeatable). Needs Premium or Fabric capacity.
        #[arg(long = "table", value_name = "NAME")]
        tables: Vec<String>,
        /// Start it.
        #[arg(long)]
        yes: bool,
    },
    /// Cancel a running refresh that was started with `--scope` or `--table`,
    /// or in the app on Premium or Fabric capacity. Add `--yes` to cancel it.
    CancelRefresh {
        #[command(flatten)]
        model: ModelRef,
        /// The refresh's request ID, as `refreshes` lists it.
        #[arg(long, value_name = "REQUEST_ID")]
        refresh: String,
        /// Cancel it.
        #[arg(long)]
        yes: bool,
    },
    /// Refresh totals of the last 7 days for every model of a capacity.
    CapacityRefreshes {
        /// Capacity ID.
        #[arg(long, value_name = "CAPACITY_ID")]
        capacity: Option<String>,
    },
    /// Check a model against best practices: a live model, or files.
    Bpa {
        #[command(flatten)]
        model: ModelRef,
        /// A `.vpax`, `.bim` or `.tmdl` file (repeatable for `.tmdl`).
        #[arg(long = "file", value_name = "FILE")]
        files: Vec<PathBuf>,
    },
    /// Show which tables and columns use a model's memory.
    Stats {
        /// A `.vpax` file, or a `.json` file with storage rows.
        #[arg(long, value_name = "FILE")]
        file: Option<PathBuf>,
        /// Also write the statistics of a `.json` file as a new VPAX file.
        #[arg(long, value_name = "FILE")]
        vpax_out: Option<PathBuf>,
    },
    /// Compare a Direct Lake model with the limits of its capacity size.
    DirectLake {
        #[command(flatten)]
        model: ModelRef,
        /// Capacity size to compare with (such as `F64`) instead of the
        /// workspace's own.
        #[arg(long)]
        sku: Option<String>,
    },
    /// Ask a model whether its tables run in Direct Lake mode right now.
    DirectLakeStatus(ModelRef),
}

impl ModelRef {
    fn key(&self, ctx: &CmdContext) -> Result<ResourceKey, String> {
        match (&self.workspace, &self.model) {
            (Some(ws), Some(model)) => Ok(ResourceKey {
                workspace_id: ws.clone(),
                item_id: model.clone(),
            }),
            _ if ctx.sample => Ok(sample_models::sample_model_key()),
            _ => Err("pass --workspace and --model with their IDs".into()),
        }
    }
}

fn json<T: serde::Serialize + ?Sized>(value: &T) -> Result<String, String> {
    serde_json::to_string_pretty(value).map_err(|e| e.to_string())
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn has_extension(path: &Path, extension: &str) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case(extension))
}

fn read(path: &Path) -> Result<Vec<u8>, String> {
    read_file(path).map_err(|e| format!("{}: {e}", path.display()))
}

/// The statistics in a file, and whether it was a VPAX file.
fn read_statistics(path: &Path) -> Result<(VpaxModel, bool), String> {
    let at = |e: String| format!("{}: {e}", path.display());
    let bytes = read(path)?;
    if has_extension(path, "json") {
        let text = String::from_utf8_lossy(&bytes);
        let rows = parse_vertipaq_dmv_json(text.trim_start_matches('\u{feff}')).map_err(at)?;
        let stem = path.file_stem().map(|n| n.to_string_lossy().into_owned());
        let model = VpaxModel::from_columns(&stem.unwrap_or_default(), &rows);
        return Ok((model, false));
    }
    let parts = read_parts(&bytes, &[DAX_MODEL_PART]).map_err(|e| at(e.to_string()))?;
    let part = parts.into_iter().next().flatten().unwrap_or_default();
    let model = parse_dax_model(&part).map_err(|e| at(e.to_string()))?;
    Ok((model, true))
}

fn read_definition(files: &[PathBuf]) -> Result<DecodedDefinition, String> {
    let mut parts = Vec::with_capacity(files.len());
    for path in files {
        let bytes = read(path)?;
        if has_extension(path, "vpax") {
            let found = read_parts_within(&bytes, &[MODEL_BIM_PART], MAX_BIM_BYTES).map_err(
                |e| match e {
                    PackageError::TooLarge => format!("{}: {e}", path.display()),
                    _ => format!(
                        "{}: {e}. It has statistics only, or is damaged",
                        path.display()
                    ),
                },
            )?;
            let bim = found.into_iter().next().flatten().unwrap_or_default();
            parts.push((MODEL_BIM_PART.to_string(), bim));
        } else {
            parts.push((file_name(path), bytes));
        }
    }
    definition_from_files(&parts).map_err(|e| e.to_string())
}

fn traits_text(rows: &[TableTrait], format: OutputFormat) -> Result<String, String> {
    if format == OutputFormat::Json {
        return json(rows);
    }
    let mut out = String::new();
    for row in rows {
        let table = row.table.as_deref().unwrap_or("(table not named)");
        out.push_str(&match (row.falls_back(), &row.fallback) {
            (Some(false), _) => format!("{table}: Direct Lake\n"),
            (Some(true), Some(reason)) => format!("{table}: falls back, reason: {reason}\n"),
            _ => format!("{table}: not reported\n"),
        });
    }
    if rows.is_empty() {
        out.push_str("The model reported no tables.\n");
    }
    Ok(out)
}

fn plan_text(plan: &WritePlan, notes: &[String]) -> String {
    let mut out = format!(
        "This would send {} {}\nfor model {}.\n",
        format!("{:?}", plan.method).to_uppercase(),
        plan.url,
        plan.target
    );
    if let Some(body) = &plan.body {
        out.push_str(&format!("Request: {body}\n"));
    }
    for note in notes {
        out.push_str(note);
        out.push('\n');
    }
    out.push_str("Nothing was sent. Add --yes to do it.");
    out
}

/// What a refresh of this scope leaves unusable.
fn scope_note(request: &RefreshRequest) -> Option<&'static str> {
    match request {
        RefreshRequest::Enhanced {
            scope: RefreshScope::DataOnly,
            ..
        } => Some(
            "Loading only data clears calculated tables, calculated columns and relationships that depend on it. Reports that use them fail until you refresh with --scope calculate.",
        ),
        _ => None,
    }
}

fn cancel_error(e: ApiError) -> String {
    if may_have_been_applied(&e) {
        format!(
            "{e}\nThe answer was lost, so the refresh may have been cancelled. Check the refresh history."
        )
    } else {
        e.to_string()
    }
}

const SAMPLE_WRITE: &str = "the sample tenant cannot be changed; leave out --sample";

pub(crate) async fn run(args: ModelsArgs, ctx: &CmdContext) -> Result<String, String> {
    let powerbi = || require_token(&args.powerbi_token, "--powerbi-token", "POWERBI_TOKEN");
    match args.command {
        ModelsCommand::Refreshes(model) => {
            let key = model.key(ctx)?;
            let history = if ctx.sample {
                sample_models::sample_refresh_history(&key, ctx.now)
            } else {
                let (transport, token) = (ReqwestTransport::new()?, powerbi()?);
                FabricClient::for_plane(Plane::PowerBi, &transport, &TokioSleeper, &token)
                    .model_refresh_history(&key)
                    .await
                    .map_err(|e| e.to_string())?
            };
            match ctx.format {
                OutputFormat::Csv => Ok(refreshes_to_csv(&key.item_id, &history, ctx.now)),
                OutputFormat::Json => json(&history),
                _ => Ok(refreshes_to_markdown(&key.item_id, &history, ctx.now)),
            }
        }
        ModelsCommand::Refresh {
            model,
            scope,
            tables,
            yes,
        } => {
            if ctx.sample {
                return Err(SAMPLE_WRITE.into());
            }
            let key = model.key(ctx)?;
            let request = if scope.is_none() && tables.is_empty() {
                RefreshRequest::Standard
            } else {
                RefreshRequest::Enhanced {
                    scope: match scope {
                        None | Some(ScopeArg::Full) => RefreshScope::Full,
                        Some(ScopeArg::Automatic) => RefreshScope::Automatic,
                        Some(ScopeArg::DataOnly) => RefreshScope::DataOnly,
                        Some(ScopeArg::Calculate) => RefreshScope::Calculate,
                    },
                    tables,
                }
            };
            let (transport, token) = (ReqwestTransport::new()?, powerbi()?);
            let client = FabricClient::for_plane(Plane::PowerBi, &transport, &TokioSleeper, &token);
            let history = client.model_refresh_history(&key).await.map_err(|e| {
                format!("the refresh history could not be read, so nothing was started: {e}")
            })?;
            if history.iter().any(|r| r.state.is_running()) {
                return Err("a refresh of this model is already running".into());
            }
            let plan = refresh_plan(&key, &key.item_id, &request);
            if !yes {
                let used = counted_last_day(&history, ctx.now);
                let mut notes = vec![
                    "A refresh loads the capacity this workspace runs on, which others share."
                        .to_string(),
                    format!(
                        "On shared capacity a model gets {SHARED_DAILY_LIMIT} refreshes a day, scheduled ones included; {used} counted in the last 24 hours."
                    ),
                ];
                notes.extend(scope_note(&request).map(str::to_string));
                return Ok(plan_text(&plan, &notes));
            }
            let write = plan
                .confirm(&Confirmation::Accepted)
                .map_err(|e| format!("not confirmed: {e:?}"))?;
            let id = client
                .start_model_refresh(write)
                .await
                .map_err(|e| e.to_string())?;
            Ok(match id {
                Some(id) => format!("Refresh started, request ID {id}."),
                None => "Refresh started.".into(),
            })
        }
        ModelsCommand::CancelRefresh {
            model,
            refresh,
            yes,
        } => {
            if ctx.sample {
                return Err(SAMPLE_WRITE.into());
            }
            let key = model.key(ctx)?;
            let plan = cancel_plan(&key, &key.item_id, &refresh);
            if !yes {
                return Ok(plan_text(
                    &plan,
                    &["The model keeps the data it had before the refresh.".into()],
                ));
            }
            let write = plan
                .confirm(&Confirmation::Accepted)
                .map_err(|e| format!("not confirmed: {e:?}"))?;
            let (transport, token) = (ReqwestTransport::new()?, powerbi()?);
            FabricClient::for_plane(Plane::PowerBi, &transport, &TokioSleeper, &token)
                .send_write_once(write)
                .await
                .map_err(cancel_error)?;
            Ok("Cancel requested. The refresh history shows when it has stopped.".into())
        }
        ModelsCommand::CapacityRefreshes { capacity } => {
            let listing = if ctx.sample {
                Listing {
                    items: sample_models::sample_refreshables(ctx.now),
                    complete: true,
                }
            } else {
                let capacity = capacity.ok_or("pass --capacity with the capacity ID")?;
                let (transport, token) = (ReqwestTransport::new()?, powerbi()?);
                FabricClient::for_plane(Plane::PowerBi, &transport, &TokioSleeper, &token)
                    .capacity_refreshables(&capacity)
                    .await
                    .map_err(|e| e.to_string())?
            };
            match ctx.format {
                OutputFormat::Json => json(&serde_json::json!({
                    "complete": listing.complete,
                    "models": listing.items,
                })),
                _ => Ok(refreshables_to_csv(
                    &listing.items,
                    listing.complete,
                    ctx.now,
                )),
            }
        }
        ModelsCommand::Bpa { model, files } => {
            let def = if files.is_empty() {
                model_definition(&model.key(ctx)?, ctx).await?
            } else {
                read_definition(&files)?
            };
            let graph = parse_semantic_model(&def);
            if graph.tables.is_empty() {
                return Err("no tables were found, so nothing was checked".into());
            }
            let report = run_bpa(&graph);
            match ctx.format {
                OutputFormat::Csv => Ok(bpa_to_csv(&report)),
                OutputFormat::Json => bpa_to_json(&report).map_err(|e| e.to_string()),
                _ => Ok(bpa_to_markdown(&report)),
            }
        }
        ModelsCommand::Stats { file, vpax_out } => {
            let (model, from_vpax) = match &file {
                Some(path) => read_statistics(path)?,
                None if ctx.sample => (sample_models::sample_statistics(), false),
                None => return Err("pass --file with a .vpax or .json file".into()),
            };
            if let Some(out) = vpax_out {
                if from_vpax {
                    return Err("the file is a VPAX file already; copy it instead".into());
                }
                let parts = model
                    .to_parts(env!("CARGO_PKG_VERSION"), ctx.now)
                    .map_err(|e| e.to_string())?;
                let zip = sqlly_services::report::xlsx::zip_archive(&parts);
                // Never over an existing file.
                let mut file = std::fs::File::create_new(&out)
                    .map_err(|e| format!("{}: {e}", out.display()))?;
                std::io::Write::write_all(&mut file, &zip)
                    .map_err(|e| format!("{}: {e}", out.display()))?;
            }
            let name = match (&file, model.name.is_empty()) {
                (Some(path), true) => file_name(path),
                _ => model.name.clone(),
            };
            let report = analyze_vertipaq(&name, model.storage_rows());
            match ctx.format {
                OutputFormat::Csv => Ok(vertipaq_to_csv(&report)),
                OutputFormat::Json => json(&report),
                _ => Ok(vertipaq_to_markdown(&report)),
            }
        }
        ModelsCommand::DirectLake { model, sku } => {
            let key = model.key(ctx)?;
            let def = model_definition(&key, ctx).await?;
            let (mut inventory, mut capacities) = direct_lake_context(&key, ctx).await?;
            if let Some(sku) = sku {
                for ws in &mut inventory.workspaces {
                    ws.capacity_id = Some("chosen".into());
                }
                capacities = vec![Capacity {
                    id: "chosen".into(),
                    display_name: sku.clone(),
                    sku,
                    region: String::new(),
                    state: String::new(),
                }];
            }
            // Table health needs the lakehouse's Delta logs, which this
            // command does not read: those tables are listed as not checked.
            let report = audit_direct_lake(&inventory, &[(key, def)], &capacities, &[]);
            match ctx.format {
                OutputFormat::Csv => Ok(direct_lake_to_csv(&report)),
                OutputFormat::Json => direct_lake_to_json(&report).map_err(|e| e.to_string()),
                _ => Ok(direct_lake_to_markdown(&report)),
            }
        }
        ModelsCommand::DirectLakeStatus(model) => {
            let key = model.key(ctx)?;
            let rows = if ctx.sample {
                sample_models::sample_table_traits()
            } else {
                let (transport, token) = (ReqwestTransport::new()?, powerbi()?);
                FabricClient::for_plane(Plane::PowerBi, &transport, &TokioSleeper, &token)
                    .model_table_traits(&key)
                    .await
                    .map_err(|e| e.to_string())?
            };
            traits_text(&rows, ctx.format)
        }
    }
}

async fn model_definition(
    key: &ResourceKey,
    ctx: &CmdContext,
) -> Result<DecodedDefinition, String> {
    if ctx.sample {
        return sqlly_fabric::sample::sample_tenant(ctx.now)
            .definitions
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, raw)| decode_definition(raw, MAX_PART_BYTES))
            .ok_or_else(|| "the sample has no definition of this model".into());
    }
    let transport = ReqwestTransport::new()?;
    let token = require_token(&ctx.token, "--token", "FABRIC_TOKEN")?;
    let raw = FabricClient::new(&transport, &TokioSleeper, &token)
        .get_definition(key)
        .await
        .map_err(|e| e.to_string())?;
    Ok(decode_definition(&raw, MAX_PART_BYTES))
}

/// The model's workspace and the capacities, which decide the limits.
async fn direct_lake_context(
    key: &ResourceKey,
    ctx: &CmdContext,
) -> Result<(Inventory, Vec<Capacity>), String> {
    if ctx.sample {
        return Ok((
            sqlly_fabric::sample::sample_inventory(ctx.now),
            sample_models::sample_capacities(),
        ));
    }
    let transport = ReqwestTransport::new()?;
    let token = require_token(&ctx.token, "--token", "FABRIC_TOKEN")?;
    let client = FabricClient::new(&transport, &TokioSleeper, &token);
    let workspaces = client.list_workspaces().await.map_err(|e| e.to_string())?;
    let workspace: Vec<Workspace> = workspaces
        .items
        .into_iter()
        .filter(|ws| ws.id == key.workspace_id)
        .collect();
    // Without the list the limits show as not checked.
    let capacities = client
        .list_capacities()
        .await
        .map(|listing| listing.items)
        .unwrap_or_default();
    let inventory = Inventory {
        workspaces: workspace,
        items: vec![Item {
            key: key.clone(),
            item_type: ItemType::SemanticModel,
            display_name: key.item_id.clone(),
            description: None,
            folder_id: None,
        }],
        failed_workspaces: Vec::new(),
        source: sqlly_fabric::FactSource::FabricRest,
        observed_at: ctx.now,
        complete: workspaces.complete,
    };
    Ok((inventory, capacities))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(sample: bool) -> CmdContext {
        CmdContext {
            sample,
            token: None,
            onelake_token: None,
            format: OutputFormat::Markdown,
            now: chrono::Utc::now(),
        }
    }

    async fn run_with(ctx: &CmdContext, command: ModelsCommand) -> Result<String, String> {
        let args = ModelsArgs {
            powerbi_token: None,
            command,
        };
        run(args, ctx).await
    }

    #[test]
    fn a_data_only_refresh_says_what_it_clears() {
        let request = |scope| RefreshRequest::Enhanced {
            scope,
            tables: Vec::new(),
        };
        assert!(scope_note(&request(RefreshScope::DataOnly)).is_some());
        assert!(scope_note(&request(RefreshScope::Full)).is_none());
        assert!(scope_note(&RefreshRequest::Standard).is_none());
    }

    #[test]
    fn a_lost_cancel_is_not_called_a_refusal() {
        assert!(cancel_error(ApiError::Transport("timed out".into())).contains("may have been"));
        let refused = ApiError::NotFound {
            message: "gone".into(),
            request_id: None,
        };
        assert!(!cancel_error(refused).contains("may have been"));
    }

    fn any_model() -> ModelRef {
        ModelRef {
            workspace: None,
            model: None,
        }
    }

    #[tokio::test]
    async fn every_read_works_on_the_sample() {
        let sample = ctx(true);
        let stats = ModelsCommand::Stats {
            file: None,
            vpax_out: None,
        };
        let direct_lake = ModelsCommand::DirectLake {
            model: any_model(),
            sku: None,
        };
        for (command, expected) in [
            (ModelsCommand::Refreshes(any_model()), "In progress"),
            (
                ModelsCommand::CapacityRefreshes { capacity: None },
                "Larkspur Sales",
            ),
            (
                ModelsCommand::Bpa {
                    model: any_model(),
                    files: Vec::new(),
                },
                "Sales",
            ),
            (stats, "order\\_guid"),
            (direct_lake, "F64"),
            (ModelsCommand::DirectLakeStatus(any_model()), "Direct Lake"),
        ] {
            let out = run_with(&sample, command).await.unwrap();
            assert!(out.contains(expected), "{expected}: {out}");
        }
    }

    #[tokio::test]
    async fn a_refresh_needs_a_model_and_never_runs_on_the_sample() {
        let refresh = || ModelsCommand::Refresh {
            model: any_model(),
            scope: None,
            tables: Vec::new(),
            yes: true,
        };
        assert_eq!(
            run_with(&ctx(true), refresh()).await,
            Err(SAMPLE_WRITE.into())
        );
        let error = run_with(&ctx(false), refresh()).await.unwrap_err();
        assert!(error.contains("--workspace"), "{error}");
    }

    #[tokio::test]
    async fn statistics_saved_as_vpax_open_again_and_never_replace_a_file() {
        let dir = std::env::temp_dir().join(format!("sqlly-vpax-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("model.vpax");
        let _ = std::fs::remove_file(&out);
        let save = || ModelsCommand::Stats {
            file: None,
            vpax_out: Some(out.clone()),
        };
        run_with(&ctx(true), save()).await.unwrap();
        let (model, from_vpax) = read_statistics(&out).unwrap();
        assert!(from_vpax);
        assert_eq!(
            model.storage_rows(),
            sample_models::sample_statistics().storage_rows()
        );
        assert!(run_with(&ctx(true), save()).await.is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
