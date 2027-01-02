//! What was spent, from the warehouse's own records.
//!
//! These reads are billed like any other query, so they run only when the
//! user asks. Each source lags behind; [`Source::lag_hours`] says how far.

use std::sync::Arc;

use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use sqlly_core::{ConnectionProfile, WarehouseSettings};
use tokio_util::sync::CancellationToken;

use super::Warehouse;
use super::decimal::{Decimal, Money};
use super::settings::{Price, PriceOrigin, SpendRules, Unit};
use crate::QueryExecutor;
use crate::tool_read::{ReadError, ToolTable, read_table};

/// Rows kept from one read. The most expensive come first.
pub const ROW_CAP: usize = 5_000;
/// Query text kept per row. A longer text has no fingerprint.
const TEXT_CHARS: usize = 20_000;
pub const MAX_DAYS: u32 = 180;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    BigQueryJobs,
    BigQueryOwnJobs,
    SnowflakeQueries,
    SnowflakeWarehouses,
    SnowflakeRates,
    DatabricksUsage,
    DatabricksQueries,
}

impl Source {
    /// The view, as the vendor names it.
    pub fn view(self) -> &'static str {
        match self {
            Self::BigQueryJobs => "INFORMATION_SCHEMA.JOBS",
            Self::BigQueryOwnJobs => "INFORMATION_SCHEMA.JOBS_BY_USER",
            Self::SnowflakeQueries => "SNOWFLAKE.ACCOUNT_USAGE.QUERY_ATTRIBUTION_HISTORY",
            Self::SnowflakeWarehouses => "SNOWFLAKE.ACCOUNT_USAGE.WAREHOUSE_METERING_HISTORY",
            Self::SnowflakeRates => "SNOWFLAKE.ORGANIZATION_USAGE.RATE_SHEET_DAILY",
            Self::DatabricksUsage => "system.billing.usage",
            Self::DatabricksQueries => "system.query.history",
        }
    }

    /// Whether its rows are single queries.
    pub fn lists_queries(self) -> bool {
        matches!(
            self,
            Self::BigQueryJobs
                | Self::BigQueryOwnJobs
                | Self::SnowflakeQueries
                | Self::DatabricksQueries
        )
    }

    /// How far behind the vendor says the view can be. 0 is near real time.
    pub fn lag_hours(self) -> u32 {
        match self {
            Self::BigQueryJobs | Self::BigQueryOwnJobs => 0,
            Self::SnowflakeQueries => 8,
            Self::SnowflakeWarehouses => 6,
            Self::SnowflakeRates => 24,
            Self::DatabricksUsage => 12,
            Self::DatabricksQueries => 1,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
    /// Calendar days in UTC, today included.
    pub days: u32,
    /// BigQuery: only the signed-in user's jobs, which needs fewer rights.
    pub mine_only: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PlanError {
    #[error("this connection is not BigQuery, Snowflake or Databricks")]
    NotAWarehouse,
    #[error("the BigQuery connection has no location, and its job records are kept per region")]
    NoRegion,
    #[error("the BigQuery connection has no billing project")]
    NoProject,
}

/// The exact statements a read sends.
pub fn statements(
    profile: &ConnectionProfile,
    rules: &SpendRules,
    request: Request,
) -> Result<Vec<(Source, String)>, PlanError> {
    let back = request.days.clamp(1, MAX_DAYS) - 1;
    match Warehouse::of(profile.database_type).ok_or(PlanError::NotAWarehouse)? {
        Warehouse::BigQuery => {
            let Some(WarehouseSettings::BigQuery(settings)) = &profile.warehouse else {
                return Err(PlanError::NoProject);
            };
            let name = |text: &str, extra: &str| {
                let text = text.trim();
                (!text.is_empty()
                    && text
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || extra.contains(c)))
                .then(|| text.to_string())
            };
            let project = name(&settings.billing_project, "-_.:").ok_or(PlanError::NoProject)?;
            let region = settings
                .location
                .as_deref()
                .and_then(|text| name(text, "-"))
                .ok_or(PlanError::NoRegion)?
                .to_lowercase();
            let (source, view) = if request.mine_only {
                (Source::BigQueryOwnJobs, "JOBS_BY_USER")
            } else {
                (Source::BigQueryJobs, "JOBS")
            };
            // A SCRIPT row repeats the totals of its own statements.
            let sql = format!(
                "SELECT job_id AS query_id, user_email AS user_name, reservation_id, statement_type, \
                 FORMAT_TIMESTAMP('%Y-%m-%d %H:%M:%S', creation_time, 'UTC') AS started_at, \
                 total_bytes_billed AS bytes_billed, SUBSTR(query, 1, {TEXT_CHARS}) AS query_text, \
                 COUNT(*) OVER () AS all_rows \
                 FROM `{project}`.`region-{region}`.INFORMATION_SCHEMA.{view} \
                 WHERE creation_time >= TIMESTAMP(DATE_SUB(CURRENT_DATE(), INTERVAL {back} DAY)) \
                 AND job_type = 'QUERY' AND state = 'DONE' \
                 AND (statement_type IS NULL OR statement_type != 'SCRIPT') \
                 ORDER BY total_bytes_billed DESC LIMIT {ROW_CAP}"
            );
            Ok(vec![(source, sql)])
        }
        Warehouse::Snowflake => {
            let since = format!(
                "DATEADD(day, -{back}, DATE_TRUNC('day', CONVERT_TIMEZONE('UTC', CURRENT_TIMESTAMP())))"
            );
            let mut list = vec![
                (
                    Source::SnowflakeQueries,
                    format!(
                        "SELECT a.QUERY_ID, a.USER_NAME, a.WAREHOUSE_NAME, a.QUERY_TAG, \
                         TO_VARCHAR(CONVERT_TIMEZONE('UTC', a.START_TIME), 'YYYY-MM-DD HH24:MI:SS') AS STARTED_AT, \
                         TO_VARCHAR(CAST(a.CREDITS_ATTRIBUTED_COMPUTE + COALESCE(a.CREDITS_USED_QUERY_ACCELERATION, 0) AS NUMBER(38, 9))) AS CREDITS, \
                         LEFT(h.QUERY_TEXT, {TEXT_CHARS}) AS QUERY_TEXT, COUNT(*) OVER () AS ALL_ROWS \
                         FROM SNOWFLAKE.ACCOUNT_USAGE.QUERY_ATTRIBUTION_HISTORY a \
                         LEFT JOIN SNOWFLAKE.ACCOUNT_USAGE.QUERY_HISTORY h \
                         ON h.QUERY_ID = a.QUERY_ID AND h.START_TIME >= DATEADD(day, -1, {since}) \
                         WHERE a.START_TIME >= {since} \
                         ORDER BY a.CREDITS_ATTRIBUTED_COMPUTE DESC LIMIT {ROW_CAP}"
                    ),
                ),
                (
                    Source::SnowflakeWarehouses,
                    format!(
                        "SELECT WAREHOUSE_NAME, \
                         TO_VARCHAR(CONVERT_TIMEZONE('UTC', START_TIME), 'YYYY-MM-DD') AS USAGE_DAY, \
                         TO_VARCHAR(CAST(SUM(CREDITS_USED) AS NUMBER(38, 9))) AS CREDITS, \
                         TO_VARCHAR(CAST(SUM(CREDITS_USED_COMPUTE) AS NUMBER(38, 9))) AS COMPUTE, \
                         TO_VARCHAR(CAST(IFF(COUNT(CREDITS_ATTRIBUTED_COMPUTE_QUERIES) = COUNT(*), \
                         SUM(CREDITS_ATTRIBUTED_COMPUTE_QUERIES), NULL) AS NUMBER(38, 9))) AS ATTRIBUTED \
                         FROM SNOWFLAKE.ACCOUNT_USAGE.WAREHOUSE_METERING_HISTORY \
                         WHERE START_TIME >= {since} \
                         GROUP BY WAREHOUSE_NAME, TO_VARCHAR(CONVERT_TIMEZONE('UTC', START_TIME), 'YYYY-MM-DD') \
                         ORDER BY USAGE_DAY DESC, WAREHOUSE_NAME"
                    ),
                ),
            ];
            if !own_price(rules, Unit::Credit) {
                list.push((
                    Source::SnowflakeRates,
                    "SELECT TO_VARCHAR(DATE, 'YYYY-MM-DD') AS RATE_DAY, REGION, SERVICE_TYPE, CURRENCY, \
                     TO_VARCHAR(EFFECTIVE_RATE) AS RATE \
                     FROM SNOWFLAKE.ORGANIZATION_USAGE.RATE_SHEET_DAILY \
                     WHERE ACCOUNT_LOCATOR = CURRENT_ACCOUNT() \
                     AND DATE >= DATEADD(day, -35, CURRENT_DATE()) \
                     AND LOWER(RATING_TYPE) = 'compute' AND LOWER(BILLING_TYPE) = 'consumption' \
                     AND NOT IS_ADJUSTMENT \
                     ORDER BY DATE DESC"
                        .to_string(),
                ));
            }
            Ok(list)
        }
        Warehouse::Databricks => {
            let today = "to_date(to_utc_timestamp(current_timestamp(), current_timezone()))";
            let started = "to_utc_timestamp(start_time, current_timezone())";
            Ok(vec![
                (
                    Source::DatabricksUsage,
                    format!(
                        "SELECT u.usage_metadata.warehouse_id AS warehouse_id, \
                         CAST(u.usage_date AS STRING) AS usage_day, u.sku_name, u.usage_unit, \
                         CAST(SUM(u.usage_quantity) AS STRING) AS quantity, p.currency_code, \
                         CAST(p.pricing.effective_list.default AS STRING) AS unit_price \
                         FROM system.billing.usage u LEFT JOIN system.billing.list_prices p \
                         ON u.sku_name = p.sku_name AND u.cloud = p.cloud AND u.usage_unit = p.usage_unit \
                         AND u.usage_end_time >= p.price_start_time \
                         AND (p.price_end_time IS NULL OR u.usage_end_time < p.price_end_time) \
                         WHERE u.usage_date >= date_sub({today}, {back}) \
                         AND u.billing_origin_product = 'SQL' \
                         AND u.usage_metadata.warehouse_id IS NOT NULL \
                         GROUP BY u.usage_metadata.warehouse_id, u.usage_date, u.sku_name, u.usage_unit, \
                         p.currency_code, p.pricing.effective_list.default \
                         HAVING SUM(u.usage_quantity) != 0 ORDER BY usage_day DESC"
                    ),
                ),
                (
                    Source::DatabricksQueries,
                    format!(
                        "SELECT statement_id AS query_id, executed_by AS user_name, \
                         compute.warehouse_id AS warehouse_id, \
                         date_format({started}, 'yyyy-MM-dd HH:mm:ss') AS started_at, \
                         total_task_duration_ms AS task_ms, \
                         SUM(total_task_duration_ms) OVER (PARTITION BY compute.warehouse_id, to_date({started})) AS day_task_ms, \
                         LEFT(statement_text, {TEXT_CHARS}) AS query_text, COUNT(*) OVER () AS all_rows \
                         FROM system.query.history \
                         WHERE {started} >= date_sub({today}, {back}) AND compute.warehouse_id IS NOT NULL \
                         ORDER BY total_task_duration_ms DESC LIMIT {ROW_CAP}"
                    ),
                ),
            ])
        }
    }
}

/// Whether the user's own price replaces the one the account could give.
fn own_price(rules: &SpendRules, unit: Unit) -> bool {
    rules
        .price
        .as_ref()
        .is_some_and(|p| p.per == unit && !matches!(p.origin, PriceOrigin::Account { .. }))
}

/// Why a row has no amount.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoAmount {
    NoPrice,
    /// Ran on reserved slots, which are paid for whether used or not.
    Slots,
    /// BigQuery prices model training by other rules.
    Model,
    NotReported,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LedgerQuery {
    pub id: String,
    pub user: Option<String>,
    pub warehouse: Option<String>,
    pub tag: Option<String>,
    pub started: Option<DateTime<Utc>>,
    pub text: Option<String>,
    pub fingerprint: Option<String>,
    /// In the warehouse's unit.
    pub quantity: Option<Decimal>,
    pub cost: Result<Money, NoAmount>,
    /// The tab it ran from, when SQLly on this computer ran it.
    pub tab: Option<String>,
}

/// One warehouse on one UTC day, idle time included.
#[derive(Clone, Debug, PartialEq)]
pub struct WarehouseDay {
    pub warehouse: String,
    pub day: NaiveDate,
    pub quantity: Decimal,
    /// Paid for while no query ran, where the vendor reports it.
    pub idle: Option<Decimal>,
    pub cost: Result<Money, NoAmount>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Ledger {
    pub warehouse: Warehouse,
    pub read_at: DateTime<Utc>,
    pub days: u32,
    pub queries: Vec<LedgerQuery>,
    /// Queries the records hold; more than `queries` when the cheapest were
    /// left out.
    pub all_queries: u64,
    /// Empty for BigQuery on demand, which has no warehouse to pay for.
    pub warehouses: Vec<WarehouseDay>,
    /// The oldest warehouse days were left out by [`ROW_CAP`].
    pub warehouses_cut: bool,
    pub price: Option<Price>,
    /// Sources that could not be read, and why.
    pub problems: Vec<(Source, ReadError)>,
    pub sources: Vec<Source>,
}

impl Ledger {
    pub fn truncated(&self) -> bool {
        self.all_queries > self.queries.len() as u64
    }

    /// Databricks bills warehouse time, not queries: each query's figure is
    /// its share of the day by task time, worked out here.
    pub fn shares_are_ours(&self) -> bool {
        self.warehouse == Warehouse::Databricks
    }

    /// Put the tab name on the runs SQLly on this computer made.
    pub fn name_tabs(&mut self, runs: &[super::runs::LocalRun]) {
        let tabs: std::collections::HashMap<&str, &str> = runs
            .iter()
            .map(|r| (r.query_id.as_str(), r.tab.as_str()))
            .collect();
        for query in &mut self.queries {
            query.tab = tabs.get(query.id.as_str()).map(|tab| (*tab).to_string());
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LedgerError {
    #[error(transparent)]
    Plan(#[from] PlanError),
    /// No source could be read; this is the first one's answer.
    #[error("{}: {error}", .view.view())]
    Read { view: Source, error: ReadError },
}

/// Send the statements and put the ledger together. This is billed.
pub async fn read(
    executor: Arc<dyn QueryExecutor>,
    profile: &ConnectionProfile,
    rules: &SpendRules,
    request: Request,
    cancel: &CancellationToken,
) -> Result<Ledger, LedgerError> {
    let mut tables: Vec<(Source, ToolTable)> = Vec::new();
    let mut problems = Vec::new();
    for (source, sql) in statements(profile, rules, request)? {
        match read_table(executor.clone(), profile, &sql, ROW_CAP, cancel).await {
            Ok(table) => tables.push((source, table)),
            Err(error) => {
                if cancel.is_cancelled() {
                    return Err(LedgerError::Read {
                        view: source,
                        error,
                    });
                }
                problems.push((source, error));
            }
        }
    }
    if tables.is_empty()
        && let Some((source, error)) = problems.first().cloned()
    {
        return Err(LedgerError::Read {
            view: source,
            error,
        });
    }
    let warehouse = Warehouse::of(profile.database_type).ok_or(PlanError::NotAWarehouse)?;
    Ok(assemble(
        warehouse,
        rules,
        &tables,
        problems,
        request.days.clamp(1, MAX_DAYS),
        Utc::now(),
    ))
}

fn assemble(
    warehouse: Warehouse,
    rules: &SpendRules,
    tables: &[(Source, ToolTable)],
    problems: Vec<(Source, ReadError)>,
    days: u32,
    now: DateTime<Utc>,
) -> Ledger {
    let find = |wanted: &[Source]| {
        tables
            .iter()
            .find(|(source, _)| wanted.contains(source))
            .map(|(_, table)| table)
    };
    let mut price = rules.price.clone().filter(|p| p.per == warehouse.unit());
    let mut ledger = Ledger {
        warehouse,
        read_at: now,
        days,
        queries: Vec::new(),
        all_queries: 0,
        warehouses: Vec::new(),
        warehouses_cut: tables.iter().any(|(source, table)| {
            table.truncated
                && matches!(
                    source,
                    Source::SnowflakeWarehouses | Source::DatabricksUsage
                )
        }),
        price: None,
        problems,
        sources: tables.iter().map(|(source, _)| *source).collect(),
    };
    match warehouse {
        Warehouse::BigQuery => {
            if let Some(table) = find(&[Source::BigQueryJobs, Source::BigQueryOwnJobs]) {
                ledger.queries = bigquery_queries(table, rules);
                ledger.all_queries = all_rows(table);
            }
        }
        Warehouse::Snowflake => {
            if let Some(rate) = find(&[Source::SnowflakeRates]).and_then(|t| account_rate(t, now)) {
                price = Some(rate);
            }
            if let Some(table) = find(&[Source::SnowflakeQueries]) {
                ledger.queries = snowflake_queries(table, price.as_ref());
                ledger.all_queries = all_rows(table);
            }
            if let Some(table) = find(&[Source::SnowflakeWarehouses]) {
                ledger.warehouses = snowflake_warehouses(table, price.as_ref());
            }
        }
        Warehouse::Databricks => {
            if !own_price(rules, Unit::Dbu) {
                price = None;
            }
            if let Some(table) = find(&[Source::DatabricksUsage]) {
                ledger.warehouses = databricks_warehouses(table, price.as_ref());
                if price.is_none() {
                    price = databricks_price(table, now);
                }
            }
            if let Some(table) = find(&[Source::DatabricksQueries]) {
                ledger.queries = databricks_queries(table, &ledger.warehouses);
                ledger.all_queries = all_rows(table);
            }
        }
    }
    ledger.price = price;
    ledger
}

fn all_rows(table: &ToolTable) -> u64 {
    let said = table
        .integer(0, &["all_rows"])
        .and_then(|n| u64::try_from(n).ok())
        .unwrap_or(0);
    // A read cut short without a count still must not look whole.
    said.max(table.rows.len() as u64 + u64::from(table.truncated))
}

fn time(table: &ToolTable, row: usize, name: &str) -> Option<DateTime<Utc>> {
    let text = table.text(row, &[name])?;
    let text = text.get(..19)?.replace('T', " ");
    NaiveDateTime::parse_from_str(&text, "%Y-%m-%d %H:%M:%S")
        .ok()
        .map(|t| t.and_utc())
}

fn day(table: &ToolTable, row: usize, name: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(table.text(row, &[name])?.get(..10)?, "%Y-%m-%d").ok()
}

fn decimal(table: &ToolTable, row: usize, name: &str) -> Option<Decimal> {
    Decimal::parse(&table.text(row, &[name])?)
}

/// The text and its fingerprint; none for a text that was cut or withheld.
fn text_of(
    table: &ToolTable,
    row: usize,
    warehouse: Warehouse,
) -> (Option<String>, Option<String>) {
    let text = table
        .text(row, &["query_text"])
        .filter(|t| !t.eq_ignore_ascii_case("<redacted>"));
    let print = text
        .as_ref()
        .filter(|t| t.chars().count() < TEXT_CHARS)
        .map(|t| super::runs::fingerprint(t, warehouse.engine()));
    (text, print)
}

fn bigquery_queries(table: &ToolTable, rules: &SpendRules) -> Vec<LedgerQuery> {
    (0..table.rows.len())
        .filter_map(|row| {
            let id = table.text(row, &["query_id"])?;
            let bytes = table
                .integer(row, &["bytes_billed"])
                .and_then(|n| u64::try_from(n).ok());
            let reservation = table.text(row, &["reservation_id"]);
            let kind = table.text(row, &["statement_type"]).unwrap_or_default();
            let cost = if reservation.is_some() || rules.pays_for_slots {
                Err(NoAmount::Slots)
            } else if kind == "CREATE_MODEL" {
                Err(NoAmount::Model)
            } else {
                match (bytes, &rules.price) {
                    (None, _) => Err(NoAmount::NotReported),
                    (Some(_), None) => Err(NoAmount::NoPrice),
                    (Some(bytes), Some(price)) => price.for_bytes(bytes).ok_or(NoAmount::NoPrice),
                }
            };
            let (text, fingerprint) = text_of(table, row, Warehouse::BigQuery);
            Some(LedgerQuery {
                id,
                user: table.text(row, &["user_name"]),
                warehouse: reservation,
                tag: None,
                started: time(table, row, "started_at"),
                text,
                fingerprint,
                quantity: bytes.map(Decimal::tib),
                cost,
                tab: None,
            })
        })
        .collect()
}

fn priced(price: Option<&Price>, quantity: Option<Decimal>) -> Result<Money, NoAmount> {
    let quantity = quantity.ok_or(NoAmount::NotReported)?;
    price
        .and_then(|p| p.for_quantity(quantity))
        .ok_or(NoAmount::NoPrice)
}

fn snowflake_queries(table: &ToolTable, price: Option<&Price>) -> Vec<LedgerQuery> {
    (0..table.rows.len())
        .filter_map(|row| {
            let quantity = decimal(table, row, "credits");
            let (text, fingerprint) = text_of(table, row, Warehouse::Snowflake);
            Some(LedgerQuery {
                id: table.text(row, &["query_id"])?,
                user: table.text(row, &["user_name"]),
                warehouse: table.text(row, &["warehouse_name"]),
                tag: table.text(row, &["query_tag"]),
                started: time(table, row, "started_at"),
                text,
                fingerprint,
                quantity,
                cost: priced(price, quantity),
                tab: None,
            })
        })
        .collect()
}

fn snowflake_warehouses(table: &ToolTable, price: Option<&Price>) -> Vec<WarehouseDay> {
    (0..table.rows.len())
        .filter_map(|row| {
            let quantity = decimal(table, row, "credits")?;
            // Attribution arrives later than metering, and never for an
            // Adaptive Warehouse. A day with an hour of it missing has no
            // idle figure; the statement leaves it empty.
            let idle = decimal(table, row, "compute")
                .zip(decimal(table, row, "attributed"))
                .map(|(compute, attributed)| compute.less(attributed));
            Some(WarehouseDay {
                warehouse: table.text(row, &["warehouse_name"])?,
                day: day(table, row, "usage_day")?,
                quantity,
                idle,
                cost: priced(price, Some(quantity)),
            })
        })
        .collect()
}

/// The account's own rate for warehouse compute on the newest day listed.
fn account_rate(table: &ToolTable, now: DateTime<Utc>) -> Option<Price> {
    (0..table.rows.len())
        .filter(|&row| {
            table
                .text(row, &["service_type"])
                .is_some_and(|kind| kind.eq_ignore_ascii_case("WAREHOUSE_METERING"))
        })
        .filter_map(|row| Some((day(table, row, "rate_day")?, row)))
        .max_by_key(|(day, _)| *day)
        .and_then(|(_, row)| {
            Some(Price {
                per: Unit::Credit,
                amount: decimal(table, row, "rate")?,
                currency: super::settings::currency_code(&table.text(row, &["currency"])?)?,
                region: table.text(row, &["region"]),
                origin: PriceOrigin::Account {
                    source: Source::SnowflakeRates.view().to_string(),
                    read_at: now,
                },
            })
        })
}

fn databricks_warehouses(table: &ToolTable, own: Option<&Price>) -> Vec<WarehouseDay> {
    // One line per warehouse, day and SKU. The same line in two currencies
    // means its quantity was listed twice.
    let mut lines: std::collections::BTreeMap<(String, NaiveDate, String), Vec<usize>> =
        Default::default();
    for row in 0..table.rows.len() {
        if let (Some(id), Some(day)) = (
            table.text(row, &["warehouse_id"]),
            day(table, row, "usage_day"),
        ) {
            let sku = table.text(row, &["sku_name"]).unwrap_or_default();
            lines.entry((id, day, sku)).or_default().push(row);
        }
    }
    let mut out: Vec<WarehouseDay> = Vec::new();
    for ((warehouse, day, _), rows) in lines {
        let currencies: std::collections::BTreeSet<_> = rows
            .iter()
            .map(|&row| table.text(row, &["currency_code"]))
            .collect();
        let rows = if currencies.len() > 1 {
            &rows[..1]
        } else {
            &rows[..]
        };
        for &row in rows {
            let Some(quantity) = decimal(table, row, "quantity") else {
                continue;
            };
            let is_dbu = table
                .text(row, &["usage_unit"])
                .is_none_or(|unit| unit.eq_ignore_ascii_case("DBU"));
            let cost = if let Some(own) = own.filter(|_| is_dbu) {
                priced(Some(own), Some(quantity))
            } else if currencies.len() > 1 {
                Err(NoAmount::NoPrice)
            } else {
                decimal(table, row, "unit_price")
                    .zip(table.text(row, &["currency_code"]))
                    .and_then(|(price, currency)| {
                        Some(Money {
                            amount: price.times(quantity)?,
                            currency,
                        })
                    })
                    .ok_or(NoAmount::NoPrice)
            };
            if let Some(known) = out
                .last_mut()
                .filter(|w| w.warehouse == warehouse && w.day == day)
            {
                known.cost = add(&known.cost, &cost);
                known.quantity = known.quantity.plus(quantity).unwrap_or(known.quantity);
            } else {
                out.push(WarehouseDay {
                    warehouse: warehouse.clone(),
                    day,
                    quantity,
                    idle: None,
                    cost,
                });
            }
        }
    }
    out
}

/// A sum is only known when both parts are, in one currency.
fn add(a: &Result<Money, NoAmount>, b: &Result<Money, NoAmount>) -> Result<Money, NoAmount> {
    match (a, b) {
        (Ok(a), Ok(b)) if a.currency == b.currency => a
            .amount
            .plus(b.amount)
            .map(|amount| Money {
                amount,
                currency: a.currency.clone(),
            })
            .ok_or(NoAmount::NoPrice),
        (Err(why), _) | (_, Err(why)) => Err(*why),
        _ => Err(NoAmount::NoPrice),
    }
}

/// The list price to show, when every line has the same one.
fn databricks_price(table: &ToolTable, now: DateTime<Utc>) -> Option<Price> {
    let mut seen: Option<(Decimal, String)> = None;
    for row in 0..table.rows.len() {
        let here = (
            decimal(table, row, "unit_price")?,
            table.text(row, &["currency_code"])?,
        );
        if seen.as_ref().is_some_and(|known| *known != here) {
            return None;
        }
        seen = Some(here);
    }
    let (amount, currency) = seen?;
    Some(Price {
        per: Unit::Dbu,
        amount,
        currency,
        region: None,
        origin: PriceOrigin::Account {
            source: "system.billing.list_prices".to_string(),
            read_at: now,
        },
    })
}

fn databricks_queries(table: &ToolTable, billed: &[WarehouseDay]) -> Vec<LedgerQuery> {
    let days: std::collections::HashMap<(&str, NaiveDate), &WarehouseDay> = billed
        .iter()
        .map(|w| ((w.warehouse.as_str(), w.day), w))
        .collect();
    let ms = |row: usize, name: &str| {
        table
            .integer(row, &[name])
            .and_then(|n| u64::try_from(n).ok())
    };
    (0..table.rows.len())
        .filter_map(|row| {
            let warehouse = table.text(row, &["warehouse_id"]);
            let started = time(table, row, "started_at");
            let day = warehouse
                .as_deref()
                .zip(started)
                .and_then(|(id, at)| days.get(&(id, at.date_naive())));
            let part = ms(row, "task_ms").zip(ms(row, "day_task_ms"));
            let share = |of: Decimal| part.and_then(|(part, whole)| of.share(part, whole));
            let (text, fingerprint) = text_of(table, row, Warehouse::Databricks);
            Some(LedgerQuery {
                id: table.text(row, &["query_id"])?,
                user: table.text(row, &["user_name"]),
                tag: None,
                started,
                text,
                fingerprint,
                quantity: day.and_then(|day| share(day.quantity)),
                cost: match day {
                    None => Err(NoAmount::NotReported),
                    Some(day) => day.cost.clone().and_then(|money| {
                        Ok(Money {
                            amount: share(money.amount).ok_or(NoAmount::NotReported)?,
                            currency: money.currency,
                        })
                    }),
                },
                warehouse,
                tab: None,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spend::report;
    use sqlly_core::{CellValue, ResultColumn, SecretProvider, SecretRef};
    use sqlly_lang::sqlmodel::DatabaseType;

    fn table(names: &[&str], rows: &[&[&str]]) -> ToolTable {
        ToolTable {
            columns: names
                .iter()
                .map(|name| ResultColumn {
                    name: (*name).to_string(),
                    data_type: "text".into(),
                    nullable: true,
                })
                .collect(),
            rows: rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|cell| match *cell {
                            "" => CellValue::Null,
                            text => CellValue::String(text.to_string()),
                        })
                        .collect()
                })
                .collect(),
            truncated: false,
        }
    }

    fn profile(engine: DatabaseType) -> ConnectionProfile {
        let mut profile = ConnectionProfile::sql_login(
            "p",
            "host",
            "",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: String::new(),
            },
        );
        profile.database_type = engine;
        profile.warehouse = WarehouseSettings::default_for(engine);
        if let Some(WarehouseSettings::BigQuery(settings)) = profile.warehouse.as_mut() {
            settings.billing_project = "bill-1".into();
            settings.location = Some("EU".into());
        }
        profile
    }

    fn build(warehouse: Warehouse, rules: &SpendRules, tables: &[(Source, ToolTable)]) -> Ledger {
        assemble(
            warehouse,
            rules,
            tables,
            Vec::new(),
            30,
            DateTime::UNIX_EPOCH,
        )
    }

    const REQUEST: Request = Request {
        days: 7,
        mine_only: false,
    };

    #[test]
    fn every_statement_is_a_read() {
        for engine in [
            DatabaseType::BigQuery,
            DatabaseType::Snowflake,
            DatabaseType::Databricks,
        ] {
            for (source, sql) in
                statements(&profile(engine), &SpendRules::default(), REQUEST).unwrap()
            {
                let verdict = sqlly_intel::query::safety::classify_select_only_for(engine, &sql);
                assert!(verdict.select_only, "{source:?}: {:?}", verdict.reason);
            }
        }
    }

    #[test]
    fn a_hostile_name_never_reaches_the_statement() {
        let mut profile = profile(DatabaseType::BigQuery);
        let set = |profile: &mut ConnectionProfile, project: &str, location: Option<&str>| {
            if let Some(WarehouseSettings::BigQuery(settings)) = profile.warehouse.as_mut() {
                settings.billing_project = project.into();
                settings.location = location.map(Into::into);
            }
        };
        let plan =
            |profile: &ConnectionProfile| statements(profile, &SpendRules::default(), REQUEST);
        assert!(
            plan(&profile).unwrap()[0]
                .1
                .contains("`bill-1`.`region-eu`.")
        );
        set(&mut profile, "a`; DROP", Some("EU"));
        assert_eq!(plan(&profile), Err(PlanError::NoProject));
        set(&mut profile, "a", Some("EU`"));
        assert_eq!(plan(&profile), Err(PlanError::NoRegion));
        set(&mut profile, "a", None);
        assert_eq!(plan(&profile), Err(PlanError::NoRegion));
    }

    #[test]
    fn bigquery_rows_on_slots_or_without_bytes_have_no_amount() {
        let rules = SpendRules {
            price: Price::bigquery_list("US"),
            ..Default::default()
        };
        let names = [
            "query_id",
            "bytes_billed",
            "reservation_id",
            "statement_type",
            "started_at",
            "query_text",
            "all_rows",
        ];
        let jobs = table(
            &names,
            &[
                &[
                    "a",
                    "1099511627776",
                    "",
                    "SELECT",
                    "2026-12-01 10:00:00",
                    "SELECT 1",
                    "9",
                ],
                &["b", "1099511627776", "p:US.r", "SELECT", "", "", "9"],
                &["c", "", "", "SELECT", "", "", "9"],
                &["d", "1099511627776", "", "CREATE_MODEL", "", "", "9"],
            ],
        );
        let ledger = build(Warehouse::BigQuery, &rules, &[(Source::BigQueryJobs, jobs)]);
        let costs: Vec<_> = ledger.queries.iter().map(|q| q.cost.clone()).collect();
        assert_eq!(costs[0].as_ref().unwrap().to_string(), "6.25 USD");
        assert_eq!(costs[1], Err(NoAmount::Slots));
        assert_eq!(costs[2], Err(NoAmount::NotReported));
        assert_eq!(costs[3], Err(NoAmount::Model));
        assert!(ledger.truncated(), "4 of 9 rows");
    }

    #[test]
    fn snowflake_takes_the_accounts_newest_rate_and_shows_idle_time() {
        let queries = table(
            &[
                "QUERY_ID",
                "WAREHOUSE_NAME",
                "CREDITS",
                "STARTED_AT",
                "QUERY_TEXT",
                "ALL_ROWS",
            ],
            &[&["q", "WH", "0.5", "2026-12-02 01:02:03", "select 1", "1"]],
        );
        let metering = table(
            &[
                "WAREHOUSE_NAME",
                "USAGE_DAY",
                "CREDITS",
                "COMPUTE",
                "ATTRIBUTED",
            ],
            &[
                &["WH", "2026-12-02", "2.1", "2", "0.5"],
                &["WH", "2026-12-03", "1", "1", ""],
            ],
        );
        let rates = table(
            &["RATE_DAY", "REGION", "SERVICE_TYPE", "CURRENCY", "RATE"],
            &[
                &["2026-12-03", "AWS_EU", "SNOWPIPE", "EUR", "9"],
                &["2026-12-01", "AWS_EU", "WAREHOUSE_METERING", "EUR", "2"],
                &["2026-12-02", "AWS_EU", "WAREHOUSE_METERING", "EUR", "3"],
            ],
        );
        let ledger = build(
            Warehouse::Snowflake,
            &SpendRules::default(),
            &[
                (Source::SnowflakeQueries, queries.clone()),
                (Source::SnowflakeWarehouses, metering),
                (Source::SnowflakeRates, rates),
            ],
        );
        assert_eq!(
            ledger.queries[0].cost.as_ref().unwrap().to_string(),
            "1.50 EUR"
        );
        assert_eq!(ledger.warehouses[0].idle, Decimal::parse("1.5"));
        assert_eq!(ledger.warehouses[1].idle, None);
        assert!(!ledger.truncated());
        let unpriced = build(
            Warehouse::Snowflake,
            &SpendRules::default(),
            &[(Source::SnowflakeQueries, queries)],
        );
        assert_eq!(unpriced.queries[0].cost, Err(NoAmount::NoPrice));
        assert_eq!(unpriced.queries[0].quantity, Decimal::parse("0.5"));
    }

    #[test]
    fn a_day_with_an_unattributed_hour_has_no_idle_figure() {
        let plan = statements(
            &profile(DatabaseType::Snowflake),
            &SpendRules::default(),
            REQUEST,
        )
        .unwrap();
        let (_, sql) = plan
            .iter()
            .find(|(source, _)| *source == Source::SnowflakeWarehouses)
            .unwrap();
        assert!(sql.contains("IFF(COUNT(CREDITS_ATTRIBUTED_COMPUTE_QUERIES) = COUNT(*)"));
    }

    #[test]
    fn a_warehouse_table_cut_short_is_not_the_whole_bill() {
        let mut metering = table(
            &["WAREHOUSE_NAME", "USAGE_DAY", "CREDITS"],
            &[&["WH", "2026-12-02", "2"]],
        );
        let sources = |table: &ToolTable| [(Source::SnowflakeWarehouses, table.clone())];
        let rules = SpendRules::default();
        assert!(!build(Warehouse::Snowflake, &rules, &sources(&metering)).warehouses_cut);
        metering.truncated = true;
        assert!(build(Warehouse::Snowflake, &rules, &sources(&metering)).warehouses_cut);
    }

    #[test]
    fn databricks_shares_add_up_to_the_bill() {
        let usage = table(
            &[
                "warehouse_id",
                "usage_day",
                "sku_name",
                "usage_unit",
                "quantity",
                "currency_code",
                "unit_price",
            ],
            &[&["w", "2026-12-02", "SQL", "DBU", "10", "USD", "0.7"]],
        );
        let history = table(
            &[
                "query_id",
                "warehouse_id",
                "started_at",
                "task_ms",
                "day_task_ms",
                "query_text",
            ],
            &[
                &["a", "w", "2026-12-02 01:00:00", "300", "400", "<REDACTED>"],
                &["b", "w", "2026-12-02 02:00:00", "100", "400", "SELECT 1"],
                &["c", "w", "2026-12-09 02:00:00", "100", "100", "SELECT 1"],
            ],
        );
        let ledger = build(
            Warehouse::Databricks,
            &SpendRules::default(),
            &[
                (Source::DatabricksUsage, usage),
                (Source::DatabricksQueries, history),
            ],
        );
        let amount = |i: usize| ledger.queries[i].cost.as_ref().unwrap().to_string();
        assert_eq!(
            (amount(0), amount(1)),
            ("5.25 USD".into(), "1.75 USD".into())
        );
        assert_eq!(ledger.queries[2].cost, Err(NoAmount::NotReported));
        assert_eq!(ledger.queries[0].fingerprint, None);
        assert_eq!(report::total(&ledger).cost.unwrap().to_string(), "7.00 USD");
    }

    #[test]
    fn a_line_in_two_currencies_is_counted_once_and_not_priced() {
        let usage = table(
            &[
                "warehouse_id",
                "usage_day",
                "sku_name",
                "usage_unit",
                "quantity",
                "currency_code",
                "unit_price",
            ],
            &[
                &["w", "2026-12-02", "SQL", "DBU", "10", "USD", "0.7"],
                &["w", "2026-12-02", "SQL", "DBU", "10", "EUR", "0.6"],
            ],
        );
        let days = databricks_warehouses(&usage, None);
        assert_eq!(days.len(), 1);
        assert_eq!(days[0].quantity, Decimal::whole(10));
        assert_eq!(days[0].cost, Err(NoAmount::NoPrice));
    }
}
