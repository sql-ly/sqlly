//! `sqlly-cli fabric onelake-ops`: mirroring status, storage use, lifecycle, retention and table metadata.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand, ValueEnum};
use sqlly_fabric::capacity::price::{CuPrice, PriceSource};
use sqlly_fabric::definition::decode_definition;
use sqlly_fabric::delta_log::{LogLimits, LogStore};
use sqlly_fabric::onelake::OneLakeClient;
use sqlly_fabric::onelake_ops::blob::BlobClient;
use sqlly_fabric::onelake_ops::browse::{BROWSE_PAGE_SIZE, browse_page, download};
use sqlly_fabric::onelake_ops::mirror_limits::{
    Impact, MirrorSource, evaluate, parse_facts, source_check_sql,
};
use sqlly_fabric::onelake_ops::report::{
    Sheet, delta_sheet, folder_sheet, iceberg_sheet, lifecycle_sheet, limits_sheet, mirror_sheet,
    move_sheet, retention_sheet, shortcut_sheet, storage_sheet, tables_sheet,
};
use sqlly_fabric::onelake_ops::retention::{parse_mirror_settings, table_retention};
use sqlly_fabric::onelake_ops::shortcuts::{ReadTest, ShortcutInfo, test_read};
use sqlly_fabric::onelake_ops::storage::{Billing, DEFAULT_MAX_PAGES, measure_storage};
use sqlly_fabric::onelake_ops::tables_api::{TableApiClient, split_table_name};
use sqlly_fabric::onelake_ops::tiers::{StoragePrices, Tier, TierUse, move_cost};
use sqlly_fabric::onelake_ops::{sample, shown_name};
use sqlly_fabric::rest::FabricClient;
use sqlly_fabric::sample::sample_inventory;
use sqlly_fabric::table_health::{TABLE_CONCURRENCY, read_lakehouse};
use sqlly_fabric::{FactSource, Item, ItemType, ResourceKey};

use super::{CmdContext, OutputFormat, ReqwestTransport, TokioSleeper, require_token};

const MAX_PART_BYTES: usize = 8 * 1024 * 1024;

#[derive(Args, Debug)]
pub struct OnelakeOpsArgs {
    #[command(subcommand)]
    pub command: OnelakeOpsCommand,
}

/// The item a command reads.
#[derive(Args, Debug)]
pub struct ItemArgs {
    /// Workspace name or ID.
    #[arg(long)]
    pub workspace: String,
    /// Item name or ID.
    #[arg(long)]
    pub item: String,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub enum SourceArg {
    AzureSqlDatabase,
    AzureSqlManagedInstance,
    #[value(name = "sql-server-2025")]
    SqlServer2025,
    /// SQL Server 2016 to 2022.
    SqlServer,
}

impl From<SourceArg> for MirrorSource {
    fn from(value: SourceArg) -> Self {
        match value {
            SourceArg::AzureSqlDatabase => Self::AzureSqlDatabase,
            SourceArg::AzureSqlManagedInstance => Self::AzureSqlManagedInstance,
            SourceArg::SqlServer2025 => Self::SqlServer2025,
            SourceArg::SqlServer => Self::SqlServerOlder,
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub enum TierArg {
    Hot,
    Cool,
    Cold,
}

impl From<TierArg> for Tier {
    fn from(value: TierArg) -> Self {
        match value {
            TierArg::Hot => Self::Hot,
            TierArg::Cool => Self::Cool,
            TierArg::Cold => Self::Cold,
        }
    }
}

/// Storage prices per GB and month. Without them Microsoft's example prices
/// are used, and the report says so.
#[derive(Args, Debug)]
pub struct PriceArgs {
    /// Your price for hot storage per GB and month.
    #[arg(long, requires_all = ["cool_price", "cold_price"])]
    pub hot_price: Option<f64>,
    /// Your price for cool storage per GB and month.
    #[arg(long, requires = "hot_price")]
    pub cool_price: Option<f64>,
    /// Your price for cold storage per GB and month.
    #[arg(long, requires = "hot_price")]
    pub cold_price: Option<f64>,
    /// Currency of the prices.
    #[arg(long, default_value = "USD")]
    pub currency: String,
}

impl PriceArgs {
    fn prices(&self) -> Result<StoragePrices, String> {
        let (Some(hot), Some(cool), Some(cold)) =
            (self.hot_price, self.cool_price, self.cold_price)
        else {
            if !self.currency.eq_ignore_ascii_case("USD") {
                return Err("--currency needs your own --hot-price, --cool-price and --cold-price: the example prices are in USD".into());
            }
            return Ok(StoragePrices::default());
        };
        if [hot, cool, cold].iter().any(|p| !p.is_finite() || *p < 0.0) {
            return Err("prices must be zero or more".into());
        }
        Ok(StoragePrices {
            hot,
            cool,
            cold,
            currency: self.currency.to_uppercase(),
            is_documentation_example: false,
        })
    }
}

#[derive(Subcommand, Debug)]
pub enum OnelakeOpsCommand {
    /// Check whether every table of a mirrored database still replicates.
    Mirrors {
        #[command(flatten)]
        target: ItemArgs,
        /// Longest accepted gap in minutes.
        #[arg(long, default_value_t = 60)]
        max_lag_minutes: u64,
        /// Exit with an error when the mirror or a table has a problem.
        #[arg(long)]
        fail_on_problem: bool,
    },
    /// Check a source database against the limits of mirroring.
    MirrorLimits {
        /// Where the source database runs.
        #[arg(long, value_enum)]
        source: SourceArg,
        /// Result of the check script, saved as CSV or tab separated text. Without it, the script to run is printed.
        #[arg(long)]
        result: Option<PathBuf>,
        /// Exit with an error when something blocks the database or a table.
        #[arg(long)]
        fail_on_problem: bool,
    },
    /// List one page of an item's folder.
    Ls {
        #[command(flatten)]
        target: ItemArgs,
        /// Folder inside the item, such as Files/raw.
        #[arg(long, default_value = "")]
        path: String,
        /// Entries per page.
        #[arg(long, default_value_t = BROWSE_PAGE_SIZE)]
        page_size: usize,
        /// The next_page value of the page before.
        #[arg(long)]
        next_page: Option<String>,
    },
    /// Save one file to this computer.
    Download {
        #[command(flatten)]
        target: ItemArgs,
        /// File inside the item, such as Files/raw/orders.csv.
        #[arg(long)]
        path: String,
        /// File to write. It must not exist yet.
        #[arg(long)]
        out: PathBuf,
    },
    /// Add up live, soft-deleted and billed bytes of an item.
    Storage {
        #[command(flatten)]
        target: ItemArgs,
        /// Listing pages to read, 5,000 files each.
        #[arg(long, default_value_t = DEFAULT_MAX_PAGES)]
        max_pages: usize,
        #[command(flatten)]
        prices: PriceArgs,
    },
    /// Estimate what moving files to another storage tier costs and saves.
    TierMove {
        #[arg(long, value_enum)]
        from: TierArg,
        #[arg(long, value_enum)]
        to: TierArg,
        /// Number of files.
        #[arg(long)]
        files: u64,
        /// Their size in GB, all together.
        #[arg(long)]
        gigabytes: f64,
        /// Your price of one capacity unit for one hour, to show the move in money.
        #[arg(long)]
        cu_price: Option<f64>,
        #[command(flatten)]
        prices: PriceArgs,
    },
    /// Show a workspace's default tier, soft delete setting and lifecycle rules. Needs the admin role.
    Lifecycle {
        /// Workspace name or ID.
        #[arg(long)]
        workspace: String,
    },
    /// List an item's shortcuts with their targets and who pays.
    Shortcuts {
        #[command(flatten)]
        target: ItemArgs,
        /// Try to list each shortcut's folder with your account.
        #[arg(long)]
        test_read: bool,
    },
    /// List an item's tables, or show one table's columns.
    Tables {
        #[command(flatten)]
        target: ItemArgs,
        /// One table, as schema.table. A plain name means dbo.
        #[arg(long)]
        table: Option<String>,
        /// Show the table as Iceberg clients see it.
        #[arg(long, requires = "table")]
        iceberg: bool,
    },
    /// Show how far back each table can be queried.
    Retention {
        #[command(flatten)]
        target: ItemArgs,
    },
}

fn render(sheet: &Sheet, format: OutputFormat) -> String {
    match format {
        OutputFormat::Csv => sheet.to_csv(),
        OutputFormat::Markdown => sheet.to_markdown(),
        OutputFormat::Json | OutputFormat::Mermaid | OutputFormat::Slack | OutputFormat::Teams => {
            sheet.to_json()
        }
    }
}

fn err(e: impl std::fmt::Display) -> String {
    shown_name(&e.to_string())
}

/// Prints the report, then fails, so a script sees both.
fn gate(out: String, failed: bool, why: &str) -> Result<String, String> {
    if failed {
        println!("{out}");
        return Err(why.to_string());
    }
    Ok(out)
}

/// One match by ID, else by name. Two items with one name need the ID.
fn pick<'a, T>(
    all: &'a [T],
    wanted: &str,
    what: &str,
    id: impl Fn(&T) -> &str,
    name: impl Fn(&T) -> &str,
) -> Result<&'a T, String> {
    if let Some(hit) = all.iter().find(|x| id(x).eq_ignore_ascii_case(wanted)) {
        return Ok(hit);
    }
    let mut hits = all
        .iter()
        .filter(|x| name(x).to_lowercase() == wanted.to_lowercase());
    match (hits.next(), hits.next()) {
        (Some(hit), None) => Ok(hit),
        (Some(_), Some(_)) => Err(format!(
            "more than one {what} is called `{wanted}`: pass its ID"
        )),
        (None, _) => Err(format!("no {what} `{wanted}` was found")),
    }
}

struct Live {
    transport: ReqwestTransport,
    sleeper: TokioSleeper,
    fabric_token: String,
}

impl Live {
    fn new(ctx: &CmdContext) -> Result<Self, String> {
        Ok(Self {
            transport: ReqwestTransport::new()?,
            sleeper: TokioSleeper,
            fabric_token: require_token(&ctx.token, "--token", "FABRIC_TOKEN")?,
        })
    }

    fn client(&self) -> FabricClient<'_, ReqwestTransport, TokioSleeper> {
        FabricClient::new(&self.transport, &self.sleeper, &self.fabric_token)
    }

    async fn workspace(&self, wanted: &str) -> Result<sqlly_fabric::Workspace, String> {
        let list = self.client().list_workspaces().await.map_err(err)?;
        pick(
            &list.items,
            wanted,
            "workspace",
            |w| &w.id,
            |w| &w.display_name,
        )
        .cloned()
    }

    async fn item(&self, args: &ItemArgs) -> Result<(sqlly_fabric::Workspace, Item), String> {
        let ws = self.workspace(&args.workspace).await?;
        let items = self.client().list_items(&ws.id).await.map_err(err)?;
        let item = pick_item(&items.items, &args.item)?;
        Ok((ws, item))
    }
}

/// A lakehouse, its SQL endpoint and its default model share one name; only
/// items with files count here.
fn pick_item(items: &[Item], wanted: &str) -> Result<Item, String> {
    let with_files: Vec<Item> = items
        .iter()
        .filter(|i| {
            i.key.item_id.eq_ignore_ascii_case(wanted)
                || !matches!(
                    i.item_type.api_name(),
                    "SQLEndpoint" | "SemanticModel" | "Report"
                )
        })
        .cloned()
        .collect();
    pick(
        &with_files,
        wanted,
        "item",
        |i| &i.key.item_id,
        |i| &i.display_name,
    )
    .cloned()
}

fn sample_item(args: &ItemArgs, ctx: &CmdContext) -> Result<Item, String> {
    let inv = sample_inventory(ctx.now);
    let ws = pick(
        &inv.workspaces,
        &args.workspace,
        "sample workspace",
        |w| &w.id,
        |w| &w.display_name,
    )?;
    let items: Vec<Item> = inv
        .items
        .iter()
        .cloned()
        .chain(sample::mirrors())
        .filter(|i| i.key.workspace_id == ws.id)
        .collect();
    pick_item(&items, &args.item)
}

fn storage_token(ctx: &CmdContext) -> Result<String, String> {
    require_token(&ctx.onelake_token, "--onelake-token", "ONELAKE_TOKEN")
}

fn need_mirror(item: &Item) -> Result<(), String> {
    if item.item_type == ItemType::MirroredDatabase {
        Ok(())
    } else {
        Err(format!(
            "`{}` is not a mirrored database",
            item.display_name
        ))
    }
}

pub(crate) async fn run(args: OnelakeOpsArgs, ctx: &CmdContext) -> Result<String, String> {
    match args.command {
        OnelakeOpsCommand::Mirrors {
            target,
            max_lag_minutes,
            fail_on_problem,
        } => {
            let max_lag = max_lag_minutes.saturating_mul(60);
            let (item, report) = if ctx.sample {
                let item = sample_item(&target, ctx)?;
                need_mirror(&item)?;
                let report = sample::mirror_report(&item.key, max_lag, ctx.now)
                    .ok_or("the sample has no such mirror")?;
                (item, report)
            } else {
                let live = Live::new(ctx)?;
                let (ws, item) = live.item(&target).await?;
                need_mirror(&item)?;
                let report = live
                    .client()
                    .check_mirror(&item.key, ws.capacity_id.as_deref(), max_lag, ctx.now)
                    .await
                    .map_err(err)?;
                (item, report)
            };
            let problem = report.needs_attention();
            gate(
                render(&mirror_sheet(&item.display_name, &report), ctx.format),
                fail_on_problem && problem,
                "the mirror needs attention",
            )
        }
        OnelakeOpsCommand::MirrorLimits {
            source,
            result,
            fail_on_problem,
        } => {
            let source = MirrorSource::from(source);
            let text = match result {
                Some(path) => std::fs::read_to_string(&path)
                    .map_err(|e| format!("could not read {}: {e}", path.display()))?,
                None if ctx.sample => sample::source_check_result(),
                None => return Ok(source_check_sql(source)),
            };
            let report = evaluate(source, &parse_facts(&text).map_err(err)?);
            let blocked =
                report.count(Impact::BlocksDatabase) + report.count(Impact::BlocksTable) > 0;
            gate(
                render(&limits_sheet(&report), ctx.format),
                fail_on_problem && blocked,
                "part of the source cannot be mirrored",
            )
        }
        OnelakeOpsCommand::Ls {
            target,
            path,
            page_size,
            next_page,
        } => {
            let page = if ctx.sample {
                let item = sample_item(&target, ctx)?;
                sample::folder_page(&item.key, &path, page_size, next_page.as_deref(), ctx.now)
            } else {
                let token = storage_token(ctx)?;
                let live = Live::new(ctx)?;
                let (_, item) = live.item(&target).await?;
                let client = OneLakeClient::new(&live.transport, &token, item.key);
                browse_page(&client, &path, page_size, next_page.as_deref()).await
            }
            .map_err(err)?;
            Ok(render(&folder_sheet(&page), ctx.format))
        }
        OnelakeOpsCommand::Download { target, path, out } => {
            // Refused before anything is read.
            if out.exists() {
                return Err(format!("{} already exists", out.display()));
            }
            let bytes = if ctx.sample {
                sample_item(&target, ctx)?;
                sample::file_store(ctx.now).read(&path, None).await
            } else {
                let token = storage_token(ctx)?;
                let live = Live::new(ctx)?;
                let (_, item) = live.item(&target).await?;
                download(
                    &OneLakeClient::new(&live.transport, &token, item.key),
                    &path,
                )
                .await
            }
            .map_err(err)?;
            save_new(&out, &bytes)?;
            Ok(format!("saved {} bytes to {}", bytes.len(), out.display()))
        }
        OnelakeOpsCommand::Storage {
            target,
            max_pages,
            prices,
        } => {
            let prices = prices.prices()?;
            let (item, report) = if ctx.sample {
                let item = sample_item(&target, ctx)?;
                let report = sample::storage(&item, ctx.now);
                (item, report)
            } else {
                let token = storage_token(ctx)?;
                let live = Live::new(ctx)?;
                let (_, item) = live.item(&target).await?;
                // Unknown shortcuts are reported as unknown, not as none.
                let shortcuts = live
                    .client()
                    .list_shortcut_infos(&item.key)
                    .await
                    .ok()
                    .filter(|l| l.complete)
                    .map(|l| l.items.iter().map(ShortcutInfo::full_path).collect());
                let report = measure_storage(
                    &BlobClient::new(&live.transport, &token, item.key.clone()),
                    Billing::of(&item.item_type),
                    shortcuts,
                    max_pages,
                    ctx.now,
                    |_| {},
                )
                .await
                .map_err(err)?;
                (item, report)
            };
            Ok(render(
                &storage_sheet(&item.display_name, &report, &prices),
                ctx.format,
            ))
        }
        OnelakeOpsCommand::TierMove {
            from,
            to,
            files,
            gigabytes,
            cu_price,
            prices,
        } => {
            let prices = prices.prices()?;
            Ok(render(
                &tier_move(from.into(), to.into(), files, gigabytes, cu_price, &prices)?,
                ctx.format,
            ))
        }
        OnelakeOpsCommand::Lifecycle { workspace } => {
            let (settings, rules) = if ctx.sample {
                (sample::settings(), sample::rules())
            } else {
                let live = Live::new(ctx)?;
                let ws = live.workspace(&workspace).await?;
                let client = live.client();
                (
                    client.onelake_settings(&ws.id).await.map_err(err)?,
                    client.lifecycle_rules(&ws.id).await.map_err(err)?,
                )
            };
            Ok(render(&lifecycle_sheet(&settings, Ok(&rules)), ctx.format))
        }
        OnelakeOpsCommand::Shortcuts { target, test_read } => {
            shortcuts(&target, test_read, ctx).await
        }
        OnelakeOpsCommand::Tables {
            target,
            table,
            iceberg,
        } => tables(&target, table.as_deref(), iceberg, ctx).await,
        OnelakeOpsCommand::Retention { target } => retention(&target, ctx).await,
    }
}

/// Writes a new file and never replaces one, even when it appeared after the
/// check.
fn save_new(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let shown = path.display();
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| format!("could not create {shown}: {e}"))?;
    file.write_all(bytes).map_err(|e| {
        // Half a file would look like the whole one.
        let _ = std::fs::remove_file(path);
        format!("could not write {shown}: {e}")
    })
}

fn tier_move(
    from: Tier,
    to: Tier,
    files: u64,
    gigabytes: f64,
    cu_price: Option<f64>,
    prices: &StoragePrices,
) -> Result<Sheet, String> {
    if !gigabytes.is_finite() || !(0.0..=1e9).contains(&gigabytes) || files == 0 {
        return Err("--files must be at least 1 and --gigabytes zero or more".into());
    }
    let bytes = (gigabytes * 1024.0 * 1024.0 * 1024.0) as u64;
    let moved = TierUse {
        files,
        bytes,
        blocks: bytes
            .div_ceil(sqlly_fabric::onelake_ops::tiers::TRANSACTION_BYTES)
            .max(files),
    };
    let cost = move_cost(from, to, moved, prices);
    let mut sheet = move_sheet(&cost, prices);
    if let Some(per_cu_hour) = cu_price {
        if !per_cu_hour.is_finite() || per_cu_hour < 0.0 {
            return Err("--cu-price must be zero or more".into());
        }
        let cu = CuPrice {
            per_cu_hour,
            currency: prices.currency.clone(),
            region: String::new(),
            source: PriceSource::Entered,
        };
        let money = cu.amount_for_cu_seconds(cost.cu_seconds_high());
        sheet
            .facts
            .push(("move_cost_at_most", serde_json::json!(money)));
        sheet.facts.push((
            "months_to_pay_back",
            serde_json::json!(cost.months_to_pay_back(&cu, prices)),
        ));
    }
    Ok(sheet)
}

async fn shortcuts(target: &ItemArgs, test: bool, ctx: &CmdContext) -> Result<String, String> {
    let (item, list, tests) = if ctx.sample {
        let item = sample_item(target, ctx)?;
        let list = sample::shortcuts(&item.key);
        let tests: Vec<Option<ReadTest>> = list
            .items
            .iter()
            .map(|s| test.then(|| sample::read_test(s, ctx.now)))
            .collect();
        (item, list, tests)
    } else {
        let token = if test {
            Some(storage_token(ctx)?)
        } else {
            None
        };
        let live = Live::new(ctx)?;
        let (_, item) = live.item(target).await?;
        let list = live
            .client()
            .list_shortcut_infos(&item.key)
            .await
            .map_err(err)?;
        let mut tests = Vec::new();
        for s in &list.items {
            tests.push(match &token {
                Some(token) => {
                    let client = OneLakeClient::new(&live.transport, token, item.key.clone());
                    Some(test_read(&client, s, chrono::Utc::now()).await)
                }
                None => None,
            });
        }
        (item, list, tests)
    };
    let complete = list.complete;
    let rows: Vec<(ShortcutInfo, Option<ReadTest>)> = list.items.into_iter().zip(tests).collect();
    Ok(render(
        &shortcut_sheet(&item.display_name, &item.key, &rows, complete),
        ctx.format,
    ))
}

async fn tables(
    target: &ItemArgs,
    table: Option<&str>,
    iceberg: bool,
    ctx: &CmdContext,
) -> Result<String, String> {
    let wanted = table
        .map(|t| split_table_name(t).ok_or("--table must be a table name or schema.table"))
        .transpose()?;
    let sheet = if ctx.sample {
        let item = sample_item(target, ctx)?;
        let list = sample::tables(&item.key);
        match wanted {
            None => tables_sheet(&item.display_name, &list.items, list.complete),
            Some((schema, name)) => {
                let missing = || format!("no table `{schema}.{name}` was found");
                let found = list
                    .items
                    .iter()
                    .find(|t| t.schema == schema && t.name == name)
                    .ok_or_else(missing)?;
                if iceberg {
                    let d = sample::iceberg_table(&item.key, found, ctx.now).ok_or_else(missing)?;
                    iceberg_sheet(&found.display(), &d)
                } else {
                    let d = sample::delta_table(&item.key, found, ctx.now).ok_or_else(missing)?;
                    delta_sheet(&found.display(), &d)
                }
            }
        }
    } else {
        let token = storage_token(ctx)?;
        let live = Live::new(ctx)?;
        let (_, item) = live.item(target).await?;
        let client = TableApiClient::new(&live.transport, &token, item.key.clone());
        match wanted {
            None => {
                let list = client.all_tables(|_, _| {}).await.map_err(err)?;
                tables_sheet(&item.display_name, &list.items, list.complete)
            }
            Some((schema, name)) => {
                let title = format!("{schema}.{name}");
                if iceberg {
                    let d = client.iceberg_table(schema, name).await.map_err(err)?;
                    iceberg_sheet(&title, &d)
                } else {
                    let d = client.delta_table(schema, name).await.map_err(err)?;
                    delta_sheet(&title, &d)
                }
            }
        }
    };
    Ok(render(&sheet, ctx.format))
}

async fn read_logs<S: LogStore + ?Sized>(
    store: &S,
    key: ResourceKey,
    ctx: &CmdContext,
    source: FactSource,
) -> Result<sqlly_fabric::table_health::LakehouseHealth, String> {
    read_lakehouse(
        store,
        key,
        &LogLimits::default(),
        TABLE_CONCURRENCY,
        ctx.now,
        source,
        |_, _| {},
    )
    .await
    .map_err(err)
}

async fn retention(target: &ItemArgs, ctx: &CmdContext) -> Result<String, String> {
    let (item, mirror, health) = if ctx.sample {
        let item = sample_item(target, ctx)?;
        let store = sample::log_store(&item.key, ctx.now)
            .ok_or("this sample item has no tables with a Delta log")?;
        let health = read_logs(&store, item.key.clone(), ctx, FactSource::SampleData).await?;
        let mirror = sample::mirror_settings(&item.key);
        (item, mirror, health)
    } else {
        let token = storage_token(ctx)?;
        let live = Live::new(ctx)?;
        let (_, item) = live.item(target).await?;
        let mirror = if item.item_type == ItemType::MirroredDatabase {
            let raw = live.client().get_definition(&item.key).await.map_err(err)?;
            Some(parse_mirror_settings(&decode_definition(&raw, MAX_PART_BYTES)).map_err(err)?)
        } else {
            None
        };
        let store = OneLakeClient::new(&live.transport, &token, item.key.clone());
        let health = read_logs(&store, item.key.clone(), ctx, FactSource::DeltaLog).await?;
        (item, mirror, health)
    };
    let sheet = retention_sheet(
        &item.display_name,
        mirror.as_ref().map(Ok),
        &table_retention(&health, mirror.as_ref()),
        !health.is_partial(),
    );
    Ok(render(&sheet, ctx.format))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> CmdContext {
        CmdContext {
            sample: true,
            token: None,
            onelake_token: None,
            format: OutputFormat::Json,
            now: chrono::Utc::now(),
        }
    }

    fn mirror_target(name: &str) -> ItemArgs {
        let inv = sample_inventory(chrono::Utc::now());
        let mirror = sample::mirrors()
            .into_iter()
            .find(|m| m.display_name == name)
            .unwrap();
        ItemArgs {
            workspace: inv
                .workspace(&mirror.key.workspace_id)
                .unwrap()
                .display_name
                .clone(),
            item: name.into(),
        }
    }

    #[tokio::test]
    async fn a_running_mirror_that_stopped_fails_the_check() {
        let command = |fail_on_problem| OnelakeOpsArgs {
            command: OnelakeOpsCommand::Mirrors {
                target: mirror_target("SalesMirror"),
                max_lag_minutes: 60,
                fail_on_problem,
            },
        };
        let out = run(command(false), &ctx()).await.unwrap();
        assert!(out.contains("running_but_stalled"));
        assert!(run(command(true), &ctx()).await.is_err());
    }

    #[tokio::test]
    async fn retention_of_a_mirror_with_no_setting_says_it_is_not_set() {
        let out = retention(&mirror_target("SalesMirror"), &ctx())
            .await
            .unwrap();
        assert!(out.contains("mirror_retention_note"));
    }

    #[test]
    fn a_download_never_replaces_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.csv");
        save_new(&path, b"one").unwrap();
        assert!(save_new(&path, b"two").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"one");
    }

    #[test]
    fn two_items_with_one_name_need_an_id() {
        let all = [("1", "Sales"), ("2", "sales"), ("3", "Stock")];
        let find = |w: &str| pick(&all, w, "item", |x| x.0, |x| x.1).map(|x| x.0);
        assert_eq!(find("2"), Ok("2"));
        assert_eq!(find("stock"), Ok("3"));
        assert!(find("SALES").is_err());
        assert!(find("none").is_err());
    }

    #[test]
    fn a_tier_move_checks_its_numbers() {
        let p = StoragePrices::default();
        assert!(tier_move(Tier::Hot, Tier::Cool, 0, 1.0, None, &p).is_err());
        assert!(tier_move(Tier::Hot, Tier::Cool, 1, f64::NAN, None, &p).is_err());
        let sheet = tier_move(Tier::Hot, Tier::Cool, 1, 1.0, Some(0.18), &p).unwrap();
        assert!(sheet.facts.iter().any(|(k, _)| *k == "months_to_pay_back"));
    }
}
