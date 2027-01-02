//! `sqlly-cli fabric capacity`: capacity state, prices, chargeback and cost estimates.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Utc};
use clap::{Args, Subcommand, ValueEnum};
use serde_json::{Map, Value, json};
use sqlly_ai::outbound::{Client, Feature, error_text};
use sqlly_fabric::capacity::arm::{self, ArmCapacity, PowerAction};
use sqlly_fabric::capacity::chargeback::{self, GroupBy, Usage};
use sqlly_fabric::capacity::cost::{self, Committed};
use sqlly_fabric::capacity::health::{self, Window};
use sqlly_fabric::capacity::on_demand;
use sqlly_fabric::capacity::price::{CuPrice, PriceSource};
use sqlly_fabric::capacity::retail::{PublicFetch, RetailPrices, fetch_prices};
use sqlly_fabric::capacity::table::Table;
use sqlly_fabric::capacity::{advisory, estimate, facts, kql, overage, sample, sku};
use sqlly_fabric::capacity_metrics::HOURS_PER_MONTH;
use sqlly_fabric::devops::may_have_been_applied;
use sqlly_fabric::jobs::ActivityRun;
use sqlly_fabric::plane::Plane;
use sqlly_fabric::rest::{ApiError, FabricClient, HttpReply};
use sqlly_fabric::write_plan::{Confirmation, WritePlan};

use super::{CmdContext, OutputFormat, ReqwestTransport, TokioSleeper, csv_field, require_token};

const PRICE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_PRICE_BYTES: usize = 8 * 1024 * 1024;
/// Largest file read for events, usage or activity runs.
const MAX_INPUT_BYTES: u64 = 256 * 1024 * 1024;
const ARM_TOKEN_ENV: &str = "AZURE_MANAGEMENT_TOKEN";
/// Said wherever a share is priced.
const SHARE_NOTE: &str = "Amounts are shares of a capacity that is paid for anyway, not extra charges. Discounts, credits and taxes are not included.";

#[derive(Args, Debug)]
pub struct CapacityArgs {
    #[command(subcommand)]
    command: CapacityCommand,
}

/// Where the price of a capacity unit comes from.
#[derive(Args, Debug, Clone)]
pub struct PriceArgs {
    /// Azure region, such as "West Europe" or westeurope.
    #[arg(long)]
    pub(crate) region: Option<String>,
    /// Your price for one CU hour. Without it, the public Azure price list is read.
    #[arg(long)]
    pub(crate) price: Option<f64>,
    /// Three-letter currency code.
    #[arg(long, default_value = "USD")]
    pub(crate) currency: String,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub enum KqlQuery {
    Health,
    States,
    Usage,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub enum GroupArg {
    Workspace,
    Domain,
    Item,
}

#[derive(Subcommand, Debug)]
enum CapacityCommand {
    /// List your capacities with size, region and monthly list price.
    List {
        #[command(flatten)]
        price: PriceArgs,
    },
    /// Show the Azure list prices for Fabric in one region.
    Prices {
        #[command(flatten)]
        price: PriceArgs,
        /// A file saved from an earlier `prices --raw`, to show what changed.
        #[arg(long)]
        compare: Option<PathBuf>,
        /// Print every meter, for a later --compare.
        #[arg(long)]
        raw: bool,
    },
    /// Print a KQL query for a table that receives capacity events.
    Kql {
        #[arg(long, value_enum, default_value = "health")]
        query: KqlQuery,
        /// The KQL table.
        #[arg(long)]
        table: String,
        /// Only this capacity id.
        #[arg(long)]
        capacity: Option<String>,
        #[arg(long, default_value_t = 24)]
        hours: u32,
    },
    /// Show throttling stage and utilization from exported Summary events (CSV).
    Health {
        /// Result of `kql --query health`.
        #[arg(long)]
        events: Option<PathBuf>,
        /// Result of `kql --query states`.
        #[arg(long)]
        states: Option<PathBuf>,
    },
    /// Split a capacity's price by who used it.
    Chargeback {
        /// Result of `kql --query usage`, or an export of the Fabric Chargeback app (CSV).
        #[arg(long)]
        usage: Option<PathBuf>,
        /// Only this capacity id or name.
        #[arg(long)]
        capacity: Option<String>,
        #[arg(long, value_enum, default_value = "workspace")]
        by: GroupArg,
        /// What the period cost you. Overrides the list price of --sku.
        #[arg(long)]
        paid: Option<f64>,
        /// The capacity's SKU, to price a full month at list price.
        #[arg(long)]
        sku: Option<String>,
        /// An earlier usage file, to find closed days whose figures changed.
        #[arg(long)]
        compare: Option<PathBuf>,
        #[command(flatten)]
        price: PriceArgs,
    },
    /// Compare one- and three-year reservations with pay-as-you-go.
    Reservation {
        #[arg(long)]
        sku: String,
        /// Hours a month the capacity runs.
        #[arg(long, default_value_t = HOURS_PER_MONTH)]
        hours: f64,
        #[command(flatten)]
        price: PriceArgs,
    },
    /// Compare on-demand billing (F0) with provisioned SKUs.
    OnDemand {
        /// Monthly CU hours per workload, such as "Power BI=400". Repeatable.
        #[arg(long = "use", required = true)]
        usage: Vec<String>,
        #[command(flatten)]
        price: PriceArgs,
    },
    /// Show a capacity's overage setting and the most it can add in a day.
    Overage {
        /// Capacity id.
        #[arg(long)]
        capacity: String,
        #[command(flatten)]
        price: PriceArgs,
    },
    /// Compare workspace use with a surge protection limit you enter.
    WorkspaceCap {
        #[arg(long)]
        sku: String,
        /// The limit, in percent of the capacity's day.
        #[arg(long)]
        percent: f64,
        /// CU hours the workspace used in 24 hours.
        #[arg(long)]
        used: f64,
    },
    /// Estimate what Copilot tokens use.
    Copilot {
        #[arg(long)]
        input_tokens: f64,
        /// Part of the input served from cache.
        #[arg(long, default_value_t = 0.0)]
        cached_tokens: f64,
        #[arg(long)]
        output_tokens: f64,
        /// The capacity's SKU, to show the share of its day.
        #[arg(long)]
        sku: Option<String>,
        #[command(flatten)]
        price: PriceArgs,
    },
    /// Show how much free mirroring storage is left.
    Mirroring {
        #[arg(long)]
        sku: String,
        /// Mirrored data in GB.
        #[arg(long)]
        used_gb: f64,
        /// The capacity is paused, which ends the free allowance.
        #[arg(long)]
        paused: bool,
        #[command(flatten)]
        price: PriceArgs,
    },
    /// Estimate what copying data uses, before or after a run.
    DataMovement {
        /// Hours of copying.
        #[arg(long, default_value_t = 0.0)]
        copy_hours: f64,
        /// Intelligent optimization throughput the copy uses.
        #[arg(long, default_value_t = 4.0)]
        throughput: f64,
        /// Copy job in incremental mode, which has a higher rate.
        #[arg(long)]
        incremental: bool,
        /// Activity runs that are not copies.
        #[arg(long, default_value_t = 0.0)]
        activities: f64,
        /// Activity runs of a pipeline run as JSON, instead of the figures above.
        #[arg(long)]
        run: Option<PathBuf>,
        #[arg(long)]
        sku: Option<String>,
        #[command(flatten)]
        price: PriceArgs,
    },
    /// Collect the answers Microsoft's SKU estimator asks for and suggest a size from use.
    Estimator {
        /// Compressed OneLake data in GB.
        #[arg(long)]
        data_gb: Option<f64>,
        #[arg(long)]
        tables: Option<usize>,
        #[arg(long)]
        batches_per_day: Option<f64>,
        #[arg(long)]
        workload: Vec<String>,
        /// The SKU the estimator recommended, to price it.
        #[arg(long)]
        recommended: Option<String>,
        /// Summary events (CSV), to compare with real use.
        #[arg(long)]
        events: Option<PathBuf>,
        #[command(flatten)]
        price: PriceArgs,
    },
    /// List documented changes that can move a Fabric bill.
    Advisories,
    /// Pause a capacity. Prints the cost and the plan; changes nothing without --yes and --confirm-name.
    Pause(PowerArgs),
    /// Resume a capacity. Prints the plan; changes nothing without --yes.
    Resume(PowerArgs),
}

#[derive(Args, Debug)]
pub struct PowerArgs {
    /// Azure name of the capacity.
    #[arg(long)]
    capacity: String,
    /// Hours you expect the pause to last.
    #[arg(long, default_value_t = 12.0)]
    hours: f64,
    /// Capacity units covered by a reservation, which a pause does not stop.
    #[arg(long, default_value_t = 0)]
    reserved_units: u32,
    /// Summary events (CSV), to estimate the charge for committed usage.
    #[arg(long)]
    events: Option<PathBuf>,
    /// Entra bearer token for https://management.azure.com (or set AZURE_MANAGEMENT_TOKEN).
    #[arg(long)]
    arm_token: Option<String>,
    /// Send the change.
    #[arg(long)]
    yes: bool,
    /// The capacity's name again. Needed to pause.
    #[arg(long)]
    confirm_name: Option<String>,
    #[command(flatten)]
    price: PriceArgs,
}

/// Reads the public price list. Its requests carry no token.
struct PriceFetch(Client);

impl PriceFetch {
    fn new() -> Result<Self, String> {
        Client::new(Feature::CloudDiscovery, |builder| {
            builder
                .user_agent("sqlly-cli")
                .timeout(PRICE_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
        })
        .map(Self)
        .map_err(|e| format!("failed to build HTTP client: {e}"))
    }
}

#[async_trait::async_trait(?Send)]
impl PublicFetch for PriceFetch {
    async fn get(&self, url: &str) -> Result<HttpReply, String> {
        let resp = self
            .0
            .get(url)
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|e| error_text(&e))?;
        let status = resp.status().as_u16();
        let headers = resp
            .headers()
            .iter()
            .filter_map(|(k, v)| Some((k.as_str().to_string(), v.to_str().ok()?.to_string())))
            .collect();
        let body = resp.bytes().await.map_err(|e| e.to_string())?;
        if body.len() > MAX_PRICE_BYTES {
            return Err("the price list is too large".into());
        }
        Ok(HttpReply {
            status,
            headers,
            body: String::from_utf8_lossy(&body).into_owned(),
        })
    }
}

/// A price and, when it came from Azure, the whole list it came from.
pub(crate) struct Priced {
    pub price: CuPrice,
    pub retail: Option<RetailPrices>,
}

pub(crate) async fn azure_prices(
    region: &str,
    currency: &str,
    now: DateTime<Utc>,
) -> Result<RetailPrices, String> {
    let region = sku::arm_region(region);
    let currency = currency.trim().to_ascii_uppercase();
    fetch_prices(&PriceFetch::new()?, &region, &currency, now)
        .await
        .map_err(|e| e.to_string())
}

/// The price to use: the one given, the sample's, or Azure's for `region`.
pub(crate) async fn resolve_price(
    entered: Option<f64>,
    region: Option<&str>,
    currency: &str,
    use_sample: bool,
    now: DateTime<Utc>,
) -> Result<Priced, String> {
    if let Some(per_cu_hour) = entered {
        if !(per_cu_hour.is_finite() && per_cu_hour > 0.0) {
            return Err("the price must be above zero".into());
        }
        return Ok(Priced {
            price: CuPrice {
                per_cu_hour,
                currency: currency.trim().to_ascii_uppercase(),
                region: region.map(sku::arm_region).unwrap_or_default(),
                source: PriceSource::Entered,
            },
            retail: None,
        });
    }
    if use_sample {
        return Ok(Priced {
            price: sample::price(),
            retail: None,
        });
    }
    let region = region.ok_or("pass --region to read the Azure price, or --price")?;
    let retail = azure_prices(region, currency, now).await?;
    let price = retail.cu_price().map_err(|e| e.to_string())?;
    Ok(Priced {
        price,
        retail: Some(retail),
    })
}

impl PriceArgs {
    async fn resolve(&self, ctx: &CmdContext) -> Result<Priced, String> {
        resolve_price(
            self.price,
            self.region.as_deref(),
            &self.currency,
            ctx.sample,
            ctx.now,
        )
        .await
    }

    /// A price only when the caller asked for one by naming a region or a
    /// price.
    async fn resolve_if_asked(&self, ctx: &CmdContext) -> Result<Option<Priced>, String> {
        if self.price.is_none() && self.region.is_none() && !ctx.sample {
            return Ok(None);
        }
        self.resolve(ctx).await.map(Some)
    }
}

pub(crate) fn price_json(price: &CuPrice) -> Value {
    let source = match price.source {
        PriceSource::RetailApi { fetched_at } => {
            format!("Azure Retail Prices API, read {}", fetched_at.to_rfc3339())
        }
        PriceSource::Entered => "entered".to_string(),
    };
    json!({
        "per_cu_hour": price.per_cu_hour,
        "currency": price.currency,
        "region": price.region,
        "source": source,
    })
}

fn figure_json(figures: &[facts::Figure]) -> Value {
    json!(figures)
}

pub(crate) fn units_of(name: &str) -> Result<u32, String> {
    sku::f_sku_units(name)
        .ok_or_else(|| format!("`{name}` is not an F SKU; only F SKUs have a price per unit"))
}

fn read_text(path: &Path) -> Result<String, String> {
    let fail = |e: std::io::Error| format!("cannot read {}: {e}", path.display());
    if std::fs::metadata(path).map_err(fail)?.len() > MAX_INPUT_BYTES {
        return Err(format!("{} is too large", path.display()));
    }
    std::fs::read_to_string(path).map_err(fail)
}

fn read_table(path: &Path) -> Result<Table, String> {
    read_text(path).map(|text| Table::parse(&text))
}

fn missing_column(column: String) -> String {
    format!("the input has no `{column}` column")
}

fn read_windows(path: &Path) -> Result<health::ParsedWindows, String> {
    health::parse_windows(&read_table(path)?).map_err(missing_column)
}

/// One CSV cell. Names come from the tenant, so one a spreadsheet would run
/// as a formula gets a `'` in front; numbers stay numbers.
fn csv_cell(text: &str) -> String {
    let first = text
        .trim_start_matches(|c: char| c.is_whitespace() || c.is_control())
        .chars()
        .next();
    let formula = matches!(first, Some('=' | '+' | '-' | '@')) || text.starts_with(['\t', '\r']);
    if formula && text.parse::<f64>().is_err() {
        csv_field(&format!("'{text}"))
    } else {
        csv_field(text)
    }
}

/// What is missing from the rows, which is all that a CSV shows.
fn csv_gaps(value: &Value) -> Option<String> {
    let mut gaps = Vec::new();
    if value.get("complete") == Some(&Value::Bool(false)) {
        gaps.push("the listing stopped early".to_string());
    }
    if value.get("all_rows_read") == Some(&Value::Bool(false)) {
        gaps.push("the input has more rows than were read".to_string());
    }
    if let Some(why) = value.get("possibly_incomplete").and_then(Value::as_str) {
        gaps.push(why.to_string());
    }
    if let Some(n) = value.get("rows_skipped").and_then(Value::as_u64)
        && n > 0
    {
        gaps.push(format!("{n} rows of the input could not be read"));
    }
    (!gaps.is_empty()).then(|| gaps.join("; "))
}

/// One value in every output format: JSON as it is, Markdown as lists and
/// tables, CSV when the value has `rows`.
fn render(value: &Value, format: OutputFormat) -> Result<String, String> {
    match format {
        OutputFormat::Json => serde_json::to_string_pretty(value).map_err(|e| e.to_string()),
        OutputFormat::Csv => {
            let rows = value
                .get("rows")
                .and_then(Value::as_array)
                .ok_or("this command has no table; use --format json or markdown")?;
            let table = table_text(rows, |cells| {
                let line: Vec<String> = cells.iter().map(|c| csv_cell(c)).collect();
                format!("{}\n", line.join(","))
            });
            Ok(match csv_gaps(value) {
                Some(gaps) => format!("{}\n{table}", csv_field(&format!("# PARTIAL: {gaps}"))),
                None => table,
            })
        }
        OutputFormat::Markdown => {
            let mut out = String::new();
            for (key, v) in value.as_object().into_iter().flatten() {
                match v.as_array() {
                    Some(rows) if rows.iter().any(Value::is_object) => {
                        out.push_str(&format!("\n**{key}**\n\n"));
                        let mut first = true;
                        out.push_str(&table_text(rows, |cells| {
                            let line: Vec<String> = cells.iter().map(|c| md_escape(c)).collect();
                            let rule = if std::mem::take(&mut first) {
                                format!("|{}\n", "---|".repeat(cells.len()))
                            } else {
                                String::new()
                            };
                            format!("| {} |\n{rule}", line.join(" | "))
                        }));
                    }
                    _ => out.push_str(&format!("- {key}: {}\n", md_escape(&scalar(v)))),
                }
            }
            Ok(out)
        }
        _ => Err("use --format json, csv or markdown".into()),
    }
}

/// Header then rows, each through `line`. Columns are the keys of all rows
/// in order of appearance.
fn table_text(rows: &[Value], mut line: impl FnMut(&[String]) -> String) -> String {
    let mut columns: Vec<String> = Vec::new();
    for row in rows.iter().filter_map(Value::as_object) {
        for key in row.keys() {
            if !columns.contains(key) {
                columns.push(key.clone());
            }
        }
    }
    let mut out = line(&columns);
    for row in rows {
        let cells: Vec<String> = columns
            .iter()
            .map(|c| row.get(c).map(scalar).unwrap_or_default())
            .collect();
        out.push_str(&line(&cells));
    }
    out
}

fn scalar(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn md_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('|', "\\|")
        .replace(['\r', '\n'], " ")
}

/// `value` with extra fields.
fn with(mut value: Value, extra: Value) -> Value {
    if let (Value::Object(a), Value::Object(b)) = (&mut value, extra) {
        a.extend(b);
    }
    value
}

fn money(amount: f64) -> f64 {
    (amount * 100.0).round() / 100.0
}

pub(crate) async fn run(args: CapacityArgs, ctx: &CmdContext) -> Result<String, String> {
    let value = match args.command {
        CapacityCommand::List { price } => list(&price, ctx).await?,
        CapacityCommand::Prices {
            price,
            compare,
            raw,
        } => prices(&price, compare.as_deref(), raw, ctx).await?,
        CapacityCommand::Kql {
            query,
            table,
            capacity,
            hours,
        } => {
            return Ok(match query {
                KqlQuery::Health => kql::summary_windows(&table, capacity.as_deref(), hours),
                KqlQuery::States => kql::latest_states(&table),
                KqlQuery::Usage => kql::usage(&table, capacity.as_deref(), hours),
            });
        }
        CapacityCommand::Health { events, states } => {
            let events = events.as_deref().map(read_table).transpose()?;
            let states = states.as_deref().map(read_table).transpose()?;
            health_report(events.as_ref(), states.as_ref(), ctx.sample, ctx.now)?
        }
        CapacityCommand::Chargeback {
            usage,
            capacity,
            by,
            paid,
            sku,
            compare,
            price,
        } => {
            let table = usage.as_deref().map(read_table).transpose()?;
            let mut cut = table.as_ref().and_then(Table::possibly_incomplete);
            let (parsed, complete) = load_usage(table.as_ref(), ctx.sample, ctx.now)?;
            let restated = match compare {
                Some(path) => {
                    let table = read_table(&path)?;
                    cut = cut.or(table.possibly_incomplete());
                    let (old, _) = load_usage(Some(&table), false, ctx.now)?;
                    let old = only_capacity(old.usage, capacity.as_deref());
                    let new = only_capacity(parsed.usage.clone(), capacity.as_deref());
                    chargeback::restated_days(
                        &chargeback::daily_totals(&old),
                        &chargeback::daily_totals(&new),
                        ctx.now,
                    )
                }
                None => Vec::new(),
            };
            let (paid, priced) = match (paid, &sku) {
                (Some(p), _) if p.is_finite() && p >= 0.0 => (Some(p), None),
                (Some(_), _) => return Err("--paid must not be negative".into()),
                (None, Some(name)) => {
                    let priced = price.resolve(ctx).await?;
                    let month = cost::monthly(&priced.price, units_of(name)?);
                    (Some(month), Some(priced.price))
                }
                (None, None) => (None, None),
            };
            let report = chargeback_json(
                only_capacity(parsed.usage, capacity.as_deref()),
                by,
                paid,
                sku.as_deref().map(units_of).transpose()?,
            )?;
            with(
                report,
                json!({
                    "currency": priced.as_ref().map_or(price.currency.as_str(), |p| p.currency.as_str()),
                    "price": priced.as_ref().map(price_json),
                    "paid_covers": priced.as_ref().map(|_| "one month of 730 hours at list price, shared out over the usage in the file whatever days it covers"),
                    "rows_skipped": parsed.skipped,
                    "all_rows_read": complete,
                    "possibly_incomplete": cut,
                    "restated_days": restated,
                }),
            )
        }
        CapacityCommand::Reservation { sku, hours, price } => {
            let units = units_of(&sku)?;
            let priced = price.resolve(ctx).await?;
            reservation_json(&priced, units, hours, ctx.sample)?
        }
        CapacityCommand::OnDemand { usage, price } => {
            let usage = usage
                .iter()
                .map(|u| parse_workload(u))
                .collect::<Result<Vec<_>, _>>()?;
            on_demand_json(&usage, &price.resolve(ctx).await?)?
        }
        CapacityCommand::Overage { capacity, price } => {
            let config = if ctx.sample {
                sample::overage()
            } else {
                let bearer = require_token(&ctx.token, "--token", "FABRIC_TOKEN")?;
                let transport = ReqwestTransport::new()?;
                FabricClient::new(&transport, &TokioSleeper, &bearer)
                    .get_overage_config(&capacity)
                    .await
                    .map_err(|e| e.to_string())?
            };
            let priced = price.resolve_if_asked(ctx).await?;
            overage_json(&config, priced.as_ref())
        }
        CapacityCommand::WorkspaceCap { sku, percent, used } => {
            let cap = overage::workspace_cap(units_of(&sku)?, percent, used.max(0.0))
                .ok_or("the limit must be above 0 and at most 100 percent, on F2 or larger")?;
            with(
                json!(cap),
                json!({
                    "note": "Fabric has no API that returns this limit; it is the one you entered.",
                    "source": facts::SURGE_URL,
                }),
            )
        }
        CapacityCommand::Copilot {
            input_tokens,
            cached_tokens,
            output_tokens,
            sku,
            price,
        } => {
            let cu = estimate::copilot_cu_seconds(input_tokens, cached_tokens, output_tokens);
            let priced = price.resolve_if_asked(ctx).await?;
            usage_json(
                cu,
                sku.as_deref(),
                priced.as_ref(),
                &[
                    facts::COPILOT_INPUT,
                    facts::COPILOT_CACHED_INPUT,
                    facts::COPILOT_OUTPUT,
                ],
            )?
        }
        CapacityCommand::Mirroring {
            sku,
            used_gb,
            paused,
            price,
        } => {
            let priced = price.resolve_if_asked(ctx).await?;
            let per_gb = priced
                .as_ref()
                .and_then(|p| p.retail.as_ref())
                .and_then(RetailPrices::mirror_storage);
            let h = estimate::mirror_headroom(units_of(&sku)?, paused, used_gb, per_gb);
            with(
                json!(h),
                json!({
                    "currency": priced.map(|p| p.price.currency),
                    "note": "monthly_charge is an extra charge for storage over the free allowance. It is empty without --region.",
                    "figures": figure_json(&[facts::MIRROR_FREE_TB_PER_CU, facts::GB_PER_TB]),
                }),
            )
        }
        CapacityCommand::DataMovement {
            copy_hours,
            throughput,
            incremental,
            activities,
            run,
            sku,
            price,
        } => {
            let priced = price.resolve_if_asked(ctx).await?;
            let (cu, detail) = match run {
                Some(path) => {
                    let e = estimate::pipeline_estimate(&read_activities(&path)?);
                    (e.cu_seconds(), json!({ "run": e }))
                }
                None => (
                    estimate::copy_cu_seconds(copy_hours, throughput, incremental)
                        + estimate::orchestration_cu_seconds(activities),
                    json!({}),
                ),
            };
            let copy_rate = if incremental {
                facts::COPY_INCREMENTAL_CU_HOURS
            } else {
                facts::COPY_FULL_CU_HOURS
            };
            with(
                usage_json(
                    cu,
                    sku.as_deref(),
                    priced.as_ref(),
                    &[copy_rate, facts::ORCHESTRATION_CU_HOURS],
                )?,
                detail,
            )
        }
        CapacityCommand::Estimator {
            data_gb,
            tables,
            batches_per_day,
            workload,
            recommended,
            events,
            price,
        } => {
            let inputs = estimate::EstimatorInputs {
                data_gb,
                tables,
                batches_per_day,
                workloads: workload,
            };
            let table = events.as_deref().map(read_table).transpose()?;
            let windows = match (&table, ctx.sample) {
                (Some(t), _) => health::parse_windows(t).map_err(missing_column)?.windows,
                (None, true) => sample::windows(ctx.now),
                (None, false) => Vec::new(),
            };
            let suggested: Vec<Value> = health::summarize(&windows, &BTreeMap::new())
                .iter()
                .map(suggestion_json)
                .collect();
            let recommended = match recommended {
                Some(name) => {
                    let units = units_of(&name)?;
                    let priced = price.resolve(ctx).await?;
                    json!({
                        "sku": format!("F{units}"),
                        "monthly_list_price": money(cost::monthly(&priced.price, units)),
                        "price": price_json(&priced.price),
                    })
                }
                None => Value::Null,
            };
            json!({
                "inputs": inputs,
                "estimator": facts::ESTIMATOR_URL,
                "note": "Microsoft's estimator is a web page without an API. Enter the inputs there, then pass its answer with --recommended.",
                "recommended": recommended,
                "from_real_use": suggested,
                "from_real_use_note": health::AVERAGE_NOTE,
                "possibly_incomplete": table.as_ref().and_then(Table::possibly_incomplete),
            })
        }
        CapacityCommand::Advisories => advisories_json(),
        CapacityCommand::Pause(args) => power(args, PowerAction::Pause, ctx).await?,
        CapacityCommand::Resume(args) => power(args, PowerAction::Resume, ctx).await?,
    };
    render(&value, ctx.format)
}

pub(crate) async fn list(price: &PriceArgs, ctx: &CmdContext) -> Result<Value, String> {
    let (capacities, complete) = if ctx.sample {
        (sample::capacities(), true)
    } else {
        let bearer = require_token(&ctx.token, "--token", "FABRIC_TOKEN")?;
        let transport = ReqwestTransport::new()?;
        let listing = FabricClient::new(&transport, &TokioSleeper, &bearer)
            .list_capacities()
            .await
            .map_err(|e| e.to_string())?;
        (listing.items, listing.complete)
    };
    // One read of the price list per region, however many capacities it has.
    let mut by_region: BTreeMap<String, Result<Priced, String>> = BTreeMap::new();
    let mut rows = Vec::new();
    for c in &capacities {
        let units = sku::f_sku_units(&c.sku);
        let region = sku::arm_region(&c.region);
        if units.is_some()
            && let Entry::Vacant(slot) = by_region.entry(region.clone())
        {
            let one = resolve_price(
                price.price,
                Some(&region),
                &price.currency,
                ctx.sample,
                ctx.now,
            )
            .await;
            slot.insert(one);
        }
        let (month, note) = match (units, by_region.get(&region)) {
            (Some(u), Some(Ok(p))) => (Some(money(cost::monthly(&p.price, u))), String::new()),
            (Some(_), Some(Err(e))) => (None, e.clone()),
            _ => (None, "only F SKUs have a list price per unit".to_string()),
        };
        rows.push(json!({
            "name": c.display_name,
            "id": c.id,
            "sku": c.sku,
            "capacity_units": units,
            "region": c.region,
            "state": c.state,
            "monthly_list_price": month,
            "currency": month.map(|_| price.currency.to_ascii_uppercase()),
            "note": note,
        }));
    }
    let prices: Vec<Value> = by_region
        .values()
        .filter_map(|p| p.as_ref().ok())
        .map(|p| price_json(&p.price))
        .collect();
    Ok(json!({
        "rows": rows,
        "complete": complete,
        "prices": prices,
        "note": "List price of a month of 730 hours without discounts. A paused capacity is not billed for compute.",
    }))
}

async fn prices(
    args: &PriceArgs,
    compare: Option<&Path>,
    raw: bool,
    ctx: &CmdContext,
) -> Result<Value, String> {
    if ctx.sample {
        return Ok(json!({
            "price": price_json(&sample::price()),
            "reservations": sample::reservation_terms(),
            "note": "Invented prices of the sample tenant.",
        }));
    }
    let region = args.region.as_deref().ok_or("pass --region")?;
    let retail = azure_prices(region, &args.currency, ctx.now).await?;
    if raw {
        return Ok(json!(retail));
    }
    let price = retail.cu_price().map_err(|e| e.to_string())?;
    let changes = match compare {
        Some(path) => {
            let old: RetailPrices = serde_json::from_str(&read_text(path)?)
                .map_err(|e| format!("{} is not a saved price list: {e}", path.display()))?;
            if old.region != retail.region || old.currency != retail.currency {
                return Err("the saved prices are for another region or currency".into());
            }
            json!(advisory::price_changes(&old, &retail))
        }
        None => Value::Null,
    };
    Ok(json!({
        "price": price_json(&price),
        "reservations": retail.reservations().iter().map(|t| json!({
            "years": t.years,
            "price_for_the_term_per_cu": t.term_price_per_cu,
            "per_cu_hour": t.per_cu_hour(),
        })).collect::<Vec<_>>(),
        "overage_per_cu_hour": retail.overage_rate(),
        "onelake_storage_per_gb_month": retail.onelake_storage(),
        "mirrored_storage_per_gb_month": retail.mirror_storage(),
        "meters_with_another_price": retail.odd_meters(),
        "changes": changes,
        "source": facts::RETAIL_PRICES_URL,
        "note": "Azure list prices. Prices in other currencies than USD are for reference only.",
    }))
}

fn suggestion_json(h: &health::Health) -> Value {
    let average_units = h.latest.units * h.average_pct / 100.0;
    json!({
        "capacity": h.latest.capacity_name,
        "current_units": h.latest.units,
        "average_units_used": average_units,
        "smallest_sku_for_the_average": sku::smallest_f_sku(average_units).map(|u| format!("F{u}")),
        "throttled_windows": h.throttled_windows,
        "windows": h.windows,
    })
}

pub(crate) fn health_json(h: &health::Health, now: DateTime<Utc>) -> Value {
    json!({
        "capacity": h.latest.capacity_name,
        "capacity_id": h.latest.capacity_id,
        "sku": h.latest.sku,
        "stage": h.stage,
        "paused": h.is_paused(),
        "surge_protection_active": h.state.as_ref().is_some_and(health::StateChange::surge_protection_active),
        "last_window": h.latest.start.to_rfc3339(),
        "stale": h.is_stale(now),
        "utilization_pct": h.latest.utilization_pct(),
        "average_pct": h.average_pct,
        "peak_pct": h.peak_pct,
        "next_10_minutes_pct": h.latest.delay_pct,
        "next_60_minutes_pct": h.latest.interactive_rejection_pct,
        "next_24_hours_pct": h.latest.background_rejection_pct,
        "throttled_windows": h.throttled_windows,
        "windows": h.windows,
        "pause_spikes_left_out": h.pause_spikes,
        "since": h.first.to_rfc3339(),
    })
}

pub(crate) fn health_report(
    events: Option<&Table>,
    states: Option<&Table>,
    use_sample: bool,
    now: DateTime<Utc>,
) -> Result<Value, String> {
    let (parsed, states) = match (events, use_sample) {
        (Some(events), _) => {
            let states = match states {
                Some(t) => health::parse_states(t).map_err(missing_column)?,
                None => BTreeMap::new(),
            };
            let windows = health::parse_windows(events).map_err(missing_column)?;
            (windows, states)
        }
        (None, true) => (
            health::ParsedWindows {
                windows: sample::windows(now),
                skipped: 0,
            },
            sample::states(now)
                .into_iter()
                .map(|s| (s.capacity_id.clone(), s))
                .collect(),
        ),
        (None, false) => {
            return Err("capacity events are needed: run the query that `sqlly-cli fabric capacity kql` prints and pass its result".into());
        }
    };
    let rows: Vec<Value> = health::summarize(&parsed.windows, &states)
        .iter()
        .map(|h| health_json(h, now))
        .collect();
    Ok(json!({
        "rows": rows,
        "rows_skipped": parsed.skipped,
        "all_rows_read": events.is_none_or(|t| t.complete),
        "possibly_incomplete": events.and_then(Table::possibly_incomplete),
        "average_note": health::AVERAGE_NOTE,
        "note": "Provisioned usage only; on-demand usage is not in these events. Throttling starts when a next-window percentage passes 100, unless capacity overage is on: then the excess is billed and requests go on. These events do not say whether it is on.",
        "source": facts::EVENTS_URL,
    }))
}

/// Parsed usage, and whether every row was read.
pub(crate) fn load_usage(
    table: Option<&Table>,
    use_sample: bool,
    now: DateTime<Utc>,
) -> Result<(chargeback::ParsedUsage, bool), String> {
    match (table, use_sample) {
        (Some(t), _) => Ok((
            chargeback::parse_usage(t).map_err(missing_column)?,
            t.complete,
        )),
        (None, true) => Ok((
            chargeback::ParsedUsage {
                usage: sample::usage(now),
                skipped: 0,
            },
            true,
        )),
        (None, false) => Err("usage is needed: pass a CSV file with --usage".into()),
    }
}

pub(crate) fn only_capacity(usage: Vec<Usage>, wanted: Option<&str>) -> Vec<Usage> {
    let Some(wanted) = wanted else {
        return usage;
    };
    usage
        .into_iter()
        .filter(|u| {
            u.capacity_id.eq_ignore_ascii_case(wanted)
                || u.capacity_name.eq_ignore_ascii_case(wanted)
        })
        .collect()
}

/// The shares of `paid`. Refuses to divide one capacity's price over the
/// use of several.
pub(crate) fn chargeback_json(
    usage: Vec<Usage>,
    by: GroupArg,
    paid: Option<f64>,
    units: Option<u32>,
) -> Result<Value, String> {
    let mut names: Vec<&str> = usage
        .iter()
        .map(|u| {
            if u.capacity_id.is_empty() {
                u.capacity_name.as_str()
            } else {
                u.capacity_id.as_str()
            }
        })
        .collect();
    names.sort_unstable();
    names.dedup();
    if paid.is_some() && names.len() > 1 {
        return Err(format!(
            "the file holds {} capacities; choose one with --capacity",
            names.len()
        ));
    }
    let by = match by {
        GroupArg::Workspace => GroupBy::Workspace,
        GroupArg::Domain => GroupBy::Domain,
        GroupArg::Item => GroupBy::Item,
    };
    let r = chargeback::chargeback(&usage, by, paid);
    Ok(json!({
        "rows": r.shares,
        "cu_hours": r.cu_hours,
        "paid": r.paid,
        "days": r.days,
        "used_pct_of_capacity": units.and_then(|u| r.used_pct(u)),
        "cu_hours_of_unknown_billing": r.unknown_mode_cu_hours,
        "on_demand_cu_hours_billed_separately": r.on_demand_cu_hours,
        "unbilled_preview_cu_hours": r.unbilled_cu_hours,
        "note": SHARE_NOTE,
    }))
}

pub(crate) fn reservation_json(
    priced: &Priced,
    units: u32,
    hours: f64,
    use_sample: bool,
) -> Result<Value, String> {
    let terms = match (&priced.retail, use_sample) {
        (Some(r), _) => r.reservations(),
        (None, true) => sample::reservation_terms(),
        (None, false) => {
            return Err("reservation prices come from Azure; pass --region without --price".into());
        }
    };
    if terms.is_empty() {
        return Err("Azure lists no Fabric reservation in this region".into());
    }
    let hours = hours.clamp(0.0, HOURS_PER_MONTH);
    Ok(json!({
        "rows": cost::reservations(&priced.price, &terms, units, hours),
        "capacity_units": units,
        "hours_per_month": hours,
        "pay_as_you_go_per_month": priced.price.per_cu_hour * f64::from(units) * hours,
        "price": price_json(&priced.price),
        "note": "A reservation is paid for every hour, used or not, covers one region, and does not cover storage or on-demand usage.",
        "source": facts::RESERVATION_URL,
    }))
}

/// `Power BI=400`.
pub(crate) fn parse_workload(text: &str) -> Result<(&'static on_demand::Workload, f64), String> {
    let (name, hours) = text
        .rsplit_once('=')
        .ok_or_else(|| format!("`{text}` is not NAME=CU_HOURS"))?;
    let workload = on_demand::find_workload(name).ok_or_else(|| {
        let known: Vec<&str> = on_demand::WORKLOADS.iter().map(|w| w.name).collect();
        format!(
            "unknown workload `{name}`; use one of: {}",
            known.join(", ")
        )
    })?;
    let hours = hours
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|h| h.is_finite() && *h >= 0.0)
        .ok_or_else(|| format!("`{hours}` is not a number of CU hours"))?;
    Ok((workload, hours))
}

pub(crate) fn on_demand_json(
    usage: &[(&'static on_demand::Workload, f64)],
    priced: &Priced,
) -> Result<Value, String> {
    let rated: Vec<(f64, on_demand::Rate)> = usage
        .iter()
        .map(|(w, h)| {
            let rate = on_demand::rate(w, &priced.price, priced.retail.as_ref());
            (*h, rate)
        })
        .collect();
    let c = on_demand::compare(&priced.price, &rated).ok_or("enter some CU hours")?;
    let workloads: Vec<Value> = usage
        .iter()
        .zip(&rated)
        .map(|((w, h), (_, r))| {
            json!({
                "workload": w.name,
                "cu_hours": h,
                "per_cu_hour": r.per_cu_hour,
                "rate_from": if r.from_azure { "Azure price list" } else { "your price times the documented multiplier" },
            })
        })
        .collect();
    Ok(json!({
        "rows": c.skus,
        "workloads": workloads,
        "on_demand_per_month": c.on_demand_monthly,
        "smallest_sku_that_fits_an_even_load": c.smallest_that_fits.map(|u| format!("F{u}")),
        "that_sku_is_cheaper": c.provisioned_is_cheaper(),
        "price": price_json(&priced.price),
        "note": "On-demand billing is in preview. Its usage is not smoothed and gets no reservation discount.",
        "sources": [facts::ON_DEMAND_URL, facts::MULTIPLIERS_URL],
    }))
}

fn overage_json(config: &overage::OverageConfig, priced: Option<&Priced>) -> Value {
    let listed = priced
        .and_then(|p| p.retail.as_ref())
        .and_then(RetailPrices::overage_rate);
    json!({
        "enabled": config.enabled,
        "threshold_cu_hours_per_24_hours": config.threshold_cu_hours,
        "most_extra_cost_per_24_hours": priced.and_then(|p| config.daily_exposure(&p.price, listed)),
        "price": priced.map(|p| price_json(&p.price)),
        "note": "Overage is charged on top of the capacity. Fabric checks the threshold every five minutes, so usage can pass it.",
        "source": facts::OVERAGE_URL,
    })
}

/// An estimated use, its share of a capacity's day and its list value.
pub(crate) fn usage_json(
    cu_seconds: f64,
    sku_name: Option<&str>,
    priced: Option<&Priced>,
    figures: &[facts::Figure],
) -> Result<Value, String> {
    let units = sku_name.map(units_of).transpose()?;
    Ok(json!({
        "estimated_cu_seconds": cu_seconds,
        "share_of_the_capacitys_day_pct": units.and_then(|u| estimate::day_share_pct(cu_seconds, u)),
        "list_value": priced.map(|p| p.price.amount_for_cu_seconds(cu_seconds)),
        "price": priced.map(|p| price_json(&p.price)),
        "note": "An estimate. On a provisioned capacity this is a share of what you already pay, not an extra charge.",
        "figures": figure_json(figures),
    }))
}

/// Activity runs as Fabric returns them: `{value: […]}` or a bare list.
fn read_activities(path: &Path) -> Result<Vec<ActivityRun>, String> {
    let v: Value = serde_json::from_str(&read_text(path)?)
        .map_err(|e| format!("{} is not JSON: {e}", path.display()))?;
    let list = v
        .get("value")
        .unwrap_or(&v)
        .as_array()
        .ok_or_else(|| format!("{} holds no list of activity runs", path.display()))?;
    let text = |a: &Value, k: &str| scalar(a.get(k).unwrap_or(&Value::Null));
    Ok(list
        .iter()
        .map(|a| ActivityRun {
            name: text(a, "activityName"),
            activity_type: text(a, "activityType"),
            status: text(a, "status"),
            input: a.get("input").cloned().unwrap_or(Value::Null),
            output: a.get("output").cloned().unwrap_or(Value::Null),
        })
        .collect())
}

pub(crate) fn advisories_json() -> Value {
    json!({
        "rows": advisory::DOCUMENTED,
        "announcements": advisory::RELEASE_NOTES_URL,
        "read_on": facts::READ_ON,
        "note": "Microsoft has no feed of billing changes. To find price changes yourself, save `prices --raw` and compare later. To find restated usage, use `chargeback --compare`.",
    })
}

fn plan_json(plan: &WritePlan) -> Value {
    json!({
        "operation": plan.operation,
        "target": plan.target,
        "request": format!("POST {}", plan.url),
        "needs_name": plan.needs_typed_target(),
    })
}

/// The newest window of the capacity in `path`. The Azure name and the
/// Fabric name can differ, so a file with one capacity is taken as it is.
fn newest_window(path: &Path, capacity: &ArmCapacity) -> Result<Window, String> {
    let windows = read_windows(path)?.windows;
    let named: Vec<&Window> = windows
        .iter()
        .filter(|w| w.capacity_name.eq_ignore_ascii_case(&capacity.name))
        .collect();
    let single = windows
        .iter()
        .all(|w| Some(&w.capacity_id) == windows.first().map(|f| &f.capacity_id));
    let latest = if !named.is_empty() {
        named.into_iter().max_by_key(|w| w.start)
    } else if single {
        windows.iter().max_by_key(|w| w.start)
    } else {
        return Err(format!(
            "{} holds several capacities, none named {}",
            path.display(),
            capacity.name
        ));
    };
    latest
        .cloned()
        .ok_or_else(|| format!("{} holds no events", path.display()))
}

async fn power(args: PowerArgs, action: PowerAction, ctx: &CmdContext) -> Result<Value, String> {
    let bearer = if ctx.sample {
        String::new()
    } else {
        require_token(&args.arm_token, "--arm-token", ARM_TOKEN_ENV)?
    };
    let transport = ReqwestTransport::new()?;
    let sleeper = TokioSleeper;
    let client = FabricClient::for_plane(Plane::Arm, &transport, &sleeper, &bearer);
    let (capacities, complete) = if ctx.sample {
        (sample::arm_capacities(), true)
    } else {
        let l = client
            .list_arm_capacities()
            .await
            .map_err(|e| e.to_string())?;
        (l.items, l.complete)
    };
    let mut found = capacities
        .into_iter()
        .filter(|c| c.name.eq_ignore_ascii_case(args.capacity.trim()));
    let capacity = found.next().ok_or_else(|| {
        let partial = if complete {
            ""
        } else {
            " Some subscriptions could not be read."
        };
        format!("no Azure capacity named `{}`.{partial}", args.capacity)
    })?;
    if found.next().is_some() {
        return Err(format!(
            "several subscriptions have a capacity named `{}`",
            args.capacity
        ));
    }
    let plan = arm::plan(&capacity, action).map_err(|e| e.to_string())?;
    let mut out = Map::new();
    out.insert("capacity".into(), json!(capacity));
    match action {
        PowerAction::Pause => {
            out.insert(
                "effects".into(),
                json!([
                    "Everything on this capacity stops for everyone until it is resumed.",
                    "Usage spread over the next 24 hours and carried forward is billed at once.",
                    "Storage is still billed, and mirroring loses its free storage.",
                ]),
            );
            out.insert(
                "estimate".into(),
                pause_estimate_json(&args, &capacity, ctx).await?,
            );
        }
        PowerAction::Resume => {
            out.insert(
                "effects".into(),
                json!(["The capacity's hourly price starts again."]),
            );
        }
    }
    out.insert("plan".into(), plan_json(&plan));
    out.insert("source".into(), json!(facts::PAUSE_URL));
    if !args.yes {
        out.insert(
            "sent".into(),
            json!("no; add --yes (and --confirm-name to pause)"),
        );
        return Ok(Value::Object(out));
    }
    if ctx.sample {
        return Err("the sample tenant cannot be changed".into());
    }
    let how = match args.confirm_name {
        Some(name) => Confirmation::TypedTarget(name),
        None => Confirmation::Accepted,
    };
    let confirmed = plan.confirm(&how).map_err(|_| {
        format!(
            "nothing was sent: pass --confirm-name {} exactly",
            capacity.name
        )
    })?;
    let end = client
        .change_power(&capacity, action, confirmed)
        .await
        .map_err(power_error)?;
    let done = match action {
        PowerAction::Pause => end.is_paused(),
        PowerAction::Resume => end.is_active(),
    };
    out.insert("sent".into(), json!("yes"));
    out.insert("state_now".into(), json!(end.state));
    out.insert("finished".into(), json!(done));
    Ok(Value::Object(out))
}

fn power_error(e: ApiError) -> String {
    if may_have_been_applied(&e) {
        format!(
            "{e}\nAzure's answer was lost and the capacity has not changed so far. The change may still happen: check the capacity before you try again."
        )
    } else {
        e.to_string()
    }
}

/// A failed price lookup does not hide the plan: it is said instead.
async fn pause_estimate_json(
    args: &PowerArgs,
    capacity: &ArmCapacity,
    ctx: &CmdContext,
) -> Result<Value, String> {
    let units = units_of(&capacity.sku)?;
    let region = args.price.region.as_deref().unwrap_or(&capacity.location);
    let priced = resolve_price(
        args.price.price,
        Some(region),
        &args.price.currency,
        ctx.sample,
        ctx.now,
    )
    .await;
    let window = match (&args.events, ctx.sample) {
        (Some(path), _) => Some(newest_window(path, capacity)?),
        (None, true) => sample::windows(ctx.now).pop(),
        (None, false) => None,
    };
    // What was committed then is not what a pause bills now.
    let committed = window
        .as_ref()
        .filter(|w| !w.is_stale(ctx.now))
        .map(Committed::from_window);
    let events_window = window.as_ref().map(|w| {
        json!({
            "capacity": w.capacity_name,
            "capacity_id": w.capacity_id,
            "time": w.start.to_rfc3339(),
            "stale": w.is_stale(ctx.now),
        })
    });
    let note = match (&window, &committed) {
        (_, Some(_)) => {
            "Estimate. Microsoft does not say whether smoothed usage already holds the overage, so the charge is a range."
        }
        (Some(_), None) => {
            "The newest event is too old to tell what is committed now, so the charge for committed usage is unknown. It is not zero."
        }
        (None, None) => {
            "The charge for committed usage is unknown without --events. It is not zero."
        }
    };
    let priced = match priced {
        Ok(p) => p,
        Err(e) => {
            return Ok(json!({
                "price_error": e,
                "events_window": events_window,
                "committed_usage": committed,
                "note": note,
            }));
        }
    };
    let e = cost::pause(
        &priced.price,
        units,
        args.reserved_units,
        args.hours,
        committed,
    );
    Ok(json!({
        "hours": args.hours,
        "avoided": e.avoided,
        "charged_at_once_low_high": e.charged,
        "net_low_high": e.net(),
        "break_even_hours": e.break_even_hours,
        "price": price_json(&priced.price),
        "events_window": events_window,
        "note": note,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        args: CapacityArgs,
    }

    fn ctx(format: OutputFormat) -> CmdContext {
        CmdContext {
            sample: true,
            token: None,
            onelake_token: None,
            format,
            now: Utc::now(),
        }
    }

    #[test]
    fn a_lost_answer_to_a_pause_is_not_called_a_refusal() {
        assert!(power_error(ApiError::Transport("timed out".into())).contains("may still happen"));
        let refused = ApiError::Forbidden {
            message: "no".into(),
            request_id: None,
        };
        assert!(!power_error(refused).contains("may still happen"));
    }

    fn run_sample(args: &[&str], format: OutputFormat) -> Result<String, String> {
        let cli = Cli::try_parse_from(std::iter::once("capacity").chain(args.iter().copied()))
            .map_err(|e| e.to_string())?;
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(run(cli.args, &ctx(format)))
    }

    fn json_of(args: &[&str]) -> Value {
        serde_json::from_str(&run_sample(args, OutputFormat::Json).unwrap()).unwrap()
    }

    #[test]
    fn a_pause_is_planned_and_not_sent() {
        let v = json_of(&["pause", "--capacity", "larkspurf64", "--hours", "8"]);
        assert!(v["sent"].as_str().unwrap().starts_with("no"));
        assert_eq!(v["plan"]["needs_name"], true);
        assert!(
            v["estimate"]["charged_at_once_low_high"][0]
                .as_f64()
                .unwrap()
                > 0.0
        );
        let sent = run_sample(
            &["pause", "--capacity", "larkspurf64", "--yes"],
            OutputFormat::Json,
        );
        assert!(sent.unwrap_err().contains("sample"));
    }

    #[test]
    fn old_events_do_not_price_a_pause() {
        let estimate = |start: DateTime<Utc>| {
            let file = tempfile::NamedTempFile::new().unwrap();
            let w = Window {
                start,
                ..sample::windows(start).pop().unwrap()
            };
            std::fs::write(
                file.path(),
                format!(
                    "capacityId,capacityName,capacitySku,windowStartTime,baseCapacityUnits,capacityUnitMs,interactiveDelayThresholdPercentage,interactiveRejectionThresholdPercentage,backgroundRejectionThresholdPercentage,overageTotalCapacityUnitMs\n{},{},{},{},{},{},{},{},{},{}\n",
                    w.capacity_id,
                    w.capacity_name,
                    w.sku,
                    w.start.to_rfc3339(),
                    w.units,
                    w.used_ms,
                    w.delay_pct,
                    w.interactive_rejection_pct,
                    w.background_rejection_pct,
                    w.carried_ms,
                ),
            )
            .unwrap();
            let events = file.path().to_str().unwrap();
            let v = json_of(&["pause", "--capacity", "larkspurf64", "--events", events]);
            v["estimate"].clone()
        };
        let fresh = estimate(Utc::now());
        assert!(fresh["charged_at_once_low_high"][0].as_f64().unwrap() > 0.0);
        assert_eq!(fresh["events_window"]["capacity"], "Larkspur F64");
        let old = estimate(Utc::now() - chrono::Duration::hours(24));
        for unknown in [
            "charged_at_once_low_high",
            "net_low_high",
            "break_even_hours",
        ] {
            assert_eq!(old[unknown], Value::Null, "{unknown}");
        }
        assert_eq!(old["events_window"]["stale"], true);
        assert!(old["events_window"]["time"].is_string());
        assert!(old["note"].as_str().unwrap().contains("not zero"));
    }

    #[test]
    fn usage_as_long_as_the_query_allows_is_called_possibly_incomplete() {
        let run = |rows: usize, format| {
            let file = tempfile::NamedTempFile::new().unwrap();
            let text = format!("Workspace name,CU (s)\n{}", "Sales,1\n".repeat(rows));
            std::fs::write(file.path(), text).unwrap();
            let usage = file.path().to_str().unwrap();
            run_sample(&["chargeback", "--usage", usage], format).unwrap()
        };
        let cap = kql::MAX_ROWS as usize;
        assert!(run(cap, OutputFormat::Csv).contains("possibly incomplete"));
        assert!(!run(cap - 1, OutputFormat::Csv).contains("possibly incomplete"));
        let v: Value = serde_json::from_str(&run(cap, OutputFormat::Json)).unwrap();
        assert!(v["possibly_incomplete"].is_string());
    }

    #[test]
    fn shares_add_up_and_list_in_every_format() {
        let args = ["chargeback", "--paid", "1000"];
        let v = json_of(&args);
        let sum: f64 = v["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["amount"].as_f64().unwrap())
            .sum();
        assert!((sum - 1000.0).abs() < 1e-6);
        assert!(
            run_sample(&args, OutputFormat::Csv)
                .unwrap()
                .contains("Larkspur")
        );
        let md = run_sample(&args, OutputFormat::Markdown).unwrap();
        assert!(md.contains("|---|") && md.contains("not extra charges"));
        assert!(run_sample(&args, OutputFormat::Slack).is_err());
    }

    #[test]
    fn a_csv_cell_never_runs_and_a_partial_file_says_so() {
        let v = json!({
            "rows": [{ "name": "=HYPERLINK(\"http://x\")", "tab": "\t@x", "n": -1.5 }],
            "rows_skipped": 0,
            "complete": true,
        });
        let out = render(&v, OutputFormat::Csv).unwrap();
        assert!(out.contains("'=HYPERLINK") && out.contains("'\t@x"));
        assert!(out.contains("-1.5") && !out.contains("'-1.5"));
        assert!(!out.contains('#'));
        let part = with(v, json!({ "rows_skipped": 2, "complete": false }));
        let out = render(&part, OutputFormat::Csv).unwrap();
        assert!(out.starts_with("# PARTIAL: the listing stopped early; 2 rows"));
    }

    #[test]
    fn health_says_what_its_average_and_stage_leave_out() {
        let v = json_of(&["health"]);
        assert!(
            v["average_note"]
                .as_str()
                .unwrap()
                .contains("idle or paused")
        );
        assert!(v["note"].as_str().unwrap().contains("overage"));
    }

    #[test]
    fn calculators_answer_without_a_price() {
        let args = [
            "copilot",
            "--input-tokens",
            "2000",
            "--output-tokens",
            "500",
            "--price",
            "0.18",
        ];
        let v = json_of(&args);
        assert_eq!(v["estimated_cu_seconds"], 400.0);
        assert!((v["list_value"].as_f64().unwrap() - 0.02).abs() < 1e-9);
        let v = json_of(&["mirroring", "--sku", "F2", "--used-gb", "1024"]);
        assert_eq!(v["used_pct"], 50.0);
        assert_eq!(v["monthly_charge"], Value::Null);
        assert!(
            run_sample(
                &["mirroring", "--sku", "P1", "--used-gb", "1"],
                OutputFormat::Json
            )
            .is_err()
        );
    }

    #[test]
    fn workloads_are_named_exactly() {
        assert_eq!(parse_workload("power bi=400").unwrap().1, 400.0);
        assert!(parse_workload("Power BI").is_err());
        assert!(parse_workload("Nope=1").unwrap_err().contains("Power BI"));
        assert!(parse_workload("Power BI=NaN").is_err());
        let v = json_of(&["on-demand", "--use", "Power BI=400"]);
        assert_eq!(v["that_sku_is_cheaper"], false);
    }
}
