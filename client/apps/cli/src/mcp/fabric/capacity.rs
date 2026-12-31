//! MCP tools: capacity state, prices, chargeback and cost estimates.
//!
//! Pausing and resuming are not offered here: MCP tools never write.

use chrono::Utc;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlly_fabric::capacity::table::Table;
use sqlly_fabric::capacity::{estimate, facts, kql, on_demand};
use sqlly_fabric::capacity_metrics::HOURS_PER_MONTH;

use crate::fabric_cmd::capacity as shared;
use crate::fabric_cmd::{CmdContext, OutputFormat};

/// Largest CSV text a tool accepts.
const MAX_CSV_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricCapacitiesRequest {
    /// Your price for one CU hour. Without it, the public Azure price of each capacity's region is used.
    pub price_per_cu_hour: Option<f64>,
    /// Three-letter currency code (default `USD`).
    pub currency: Option<String>,
    /// Use the built-in synthetic Larkspur sample tenant instead of live Fabric APIs.
    pub sample: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricCapacityHealthRequest {
    /// KQL table that receives capacity events. With it and without `events_csv`, the tool returns the KQL to run.
    pub table: Option<String>,
    /// Only this capacity id, for the returned KQL.
    pub capacity_id: Option<String>,
    /// Hours of history, for the returned KQL (default 24).
    pub hours: Option<u32>,
    /// CSV result of the health query.
    pub events_csv: Option<String>,
    /// CSV result of the states query.
    pub states_csv: Option<String>,
    /// Use the built-in synthetic Larkspur sample tenant.
    pub sample: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricChargebackRequest {
    /// CSV result of the usage query, or an export of the Fabric Chargeback app.
    pub usage_csv: Option<String>,
    /// KQL table that receives capacity operation events. With it and without `usage_csv`, the tool returns the KQL to run.
    pub table: Option<String>,
    /// Only this capacity id or name.
    pub capacity: Option<String>,
    /// `workspace` (default), `domain` or `item`.
    pub by: Option<String>,
    /// What the capacity cost for the period, in your currency.
    pub paid: Option<f64>,
    /// The capacity's F SKU, to show how much of it was used.
    pub sku: Option<String>,
    /// Use the built-in synthetic Larkspur sample tenant.
    pub sample: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricCostEstimateRequest {
    /// `reservation`, `on_demand`, `copilot`, `mirroring` or `data_movement`.
    pub kind: String,
    /// Azure region, such as `westeurope`, to read the public Azure price.
    pub region: Option<String>,
    /// Your price for one CU hour, instead of the Azure price.
    pub price_per_cu_hour: Option<f64>,
    /// Three-letter currency code (default `USD`).
    pub currency: Option<String>,
    /// F SKU of the capacity, such as `F64`.
    pub sku: Option<String>,
    /// `reservation`: hours a month the capacity runs (default 730).
    pub hours_per_month: Option<f64>,
    /// `on_demand`: monthly CU hours per workload, such as `Power BI=400`.
    pub usage: Option<Vec<String>>,
    /// `copilot`: input tokens.
    pub input_tokens: Option<f64>,
    /// `copilot`: part of the input served from cache.
    pub cached_tokens: Option<f64>,
    /// `copilot`: output tokens.
    pub output_tokens: Option<f64>,
    /// `mirroring`: mirrored data in GB.
    pub used_gb: Option<f64>,
    /// `data_movement`: hours of copying.
    pub copy_hours: Option<f64>,
    /// `data_movement`: intelligent optimization throughput the copy uses.
    pub throughput: Option<f64>,
    /// `data_movement`: copy job in incremental mode.
    pub incremental: Option<bool>,
    /// `data_movement`: activity runs that are not copies.
    pub activity_runs: Option<f64>,
    /// Use the invented prices of the built-in sample tenant.
    pub sample: Option<bool>,
}

/// The Fabric and price clients are not `Send`, so they run on their own
/// thread.
async fn blocking<F, Fut>(work: F) -> Result<Value, String>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<Value, String>>,
{
    tokio::task::spawn_blocking(move || super::block_on_live(work()))
        .await
        .map_err(|e| format!("Fabric background task failed: {e}"))?
}

fn text(value: &Value) -> Result<String, String> {
    serde_json::to_string_pretty(value).map_err(|e| e.to_string())
}

fn currency(given: Option<String>) -> String {
    given
        .filter(|c| !c.trim().is_empty())
        .unwrap_or_else(|| "USD".to_string())
}

fn table(csv: Option<String>) -> Result<Option<Table>, String> {
    match csv {
        Some(text) if text.len() > MAX_CSV_BYTES => Err("the CSV is too large".into()),
        Some(text) => Ok(Some(Table::parse(&text))),
        None => Ok(None),
    }
}

pub async fn handle_capacities(req: FabricCapacitiesRequest) -> Result<String, String> {
    let sample = req.sample.unwrap_or(false);
    let token = super::fabric_token();
    if !sample && token.is_none() {
        return Err(super::missing_credentials_message(
            "fabric_capacities",
            false,
        ));
    }
    let price = shared::PriceArgs {
        region: None,
        price: req.price_per_cu_hour,
        currency: currency(req.currency),
    };
    let ctx = CmdContext {
        sample,
        token,
        onelake_token: None,
        format: OutputFormat::Json,
        now: Utc::now(),
    };
    let value = blocking(move || async move { shared::list(&price, &ctx).await }).await?;
    text(&value)
}

pub async fn handle_capacity_health(req: FabricCapacityHealthRequest) -> Result<String, String> {
    let sample = req.sample.unwrap_or(false);
    if let (Some(name), None, false) = (&req.table, &req.events_csv, sample) {
        return text(&json!({
            "health_kql": kql::summary_windows(name, req.capacity_id.as_deref(), req.hours.unwrap_or(24)),
            "states_kql": kql::latest_states(name),
            "note": "Run these on the KQL database that receives the capacity events, then pass the results as events_csv and states_csv.",
            "source": facts::CREATE_STREAM_URL,
        }));
    }
    let events = table(req.events_csv)?;
    let states = table(req.states_csv)?;
    text(&shared::health_report(
        events.as_ref(),
        states.as_ref(),
        sample,
        Utc::now(),
    )?)
}

pub async fn handle_chargeback(req: FabricChargebackRequest) -> Result<String, String> {
    let sample = req.sample.unwrap_or(false);
    if let (Some(name), None, false) = (&req.table, &req.usage_csv, sample) {
        return text(&json!({
            "usage_kql": kql::usage(name, None, 24 * 30),
            "note": "Run this on the KQL database that receives capacity operation events, then pass the result as usage_csv.",
            "source": facts::OPERATION_EVENTS_URL,
        }));
    }
    let by = match req.by.as_deref().map(str::trim).unwrap_or("workspace") {
        "workspace" => shared::GroupArg::Workspace,
        "domain" => shared::GroupArg::Domain,
        "item" => shared::GroupArg::Item,
        other => {
            return Err(format!(
                "`by` must be workspace, domain or item, not `{other}`"
            ));
        }
    };
    let paid = match req.paid {
        Some(p) if !(p.is_finite() && p >= 0.0) => {
            return Err("`paid` must not be negative".into());
        }
        other => other,
    };
    let units = req.sku.as_deref().map(shared::units_of).transpose()?;
    let csv = table(req.usage_csv)?;
    let (parsed, complete) = shared::load_usage(csv.as_ref(), sample, Utc::now())?;
    let usage = shared::only_capacity(parsed.usage, req.capacity.as_deref());
    let mut value = shared::chargeback_json(usage, by, paid, units)?;
    value["rows_skipped"] = json!(parsed.skipped);
    value["all_rows_read"] = json!(complete);
    value["possibly_incomplete"] = json!(csv.as_ref().and_then(Table::possibly_incomplete));
    text(&value)
}

pub async fn handle_cost_estimate(req: FabricCostEstimateRequest) -> Result<String, String> {
    let value = blocking(move || estimate_value(req)).await?;
    text(&value)
}

async fn estimate_value(req: FabricCostEstimateRequest) -> Result<Value, String> {
    let sample = req.sample.unwrap_or(false);
    let need = |v: Option<f64>, name: &str| {
        v.filter(|n| n.is_finite() && *n >= 0.0)
            .ok_or_else(|| format!("`{name}` is needed and must not be negative"))
    };
    let units = || {
        let name = req.sku.as_deref().ok_or("`sku` is needed")?;
        shared::units_of(name)
    };
    let currency = currency(req.currency.clone());
    // A future does nothing until awaited, so no price is read for an
    // estimate that needs none.
    let price = shared::resolve_price(
        req.price_per_cu_hour,
        req.region.as_deref(),
        &currency,
        sample,
        Utc::now(),
    );
    let price_asked = sample || req.region.is_some() || req.price_per_cu_hour.is_some();
    match req.kind.trim() {
        "reservation" => {
            let hours = req.hours_per_month.unwrap_or(HOURS_PER_MONTH);
            shared::reservation_json(
                &price.await?,
                units()?,
                need(Some(hours), "hours_per_month")?,
                sample,
            )
        }
        "on_demand" => {
            let usage: Vec<(&'static on_demand::Workload, f64)> = req
                .usage
                .iter()
                .flatten()
                .map(|u| shared::parse_workload(u))
                .collect::<Result<_, _>>()?;
            shared::on_demand_json(&usage, &price.await?)
        }
        "copilot" => {
            let cu = estimate::copilot_cu_seconds(
                need(req.input_tokens, "input_tokens")?,
                need(Some(req.cached_tokens.unwrap_or(0.0)), "cached_tokens")?,
                need(req.output_tokens, "output_tokens")?,
            );
            let priced = if price_asked {
                Some(price.await?)
            } else {
                None
            };
            shared::usage_json(
                cu,
                req.sku.as_deref(),
                priced.as_ref(),
                &[
                    facts::COPILOT_INPUT,
                    facts::COPILOT_CACHED_INPUT,
                    facts::COPILOT_OUTPUT,
                ],
            )
        }
        "mirroring" => {
            let used = need(req.used_gb, "used_gb")?;
            let units = units()?;
            let priced = if price_asked {
                Some(price.await?)
            } else {
                None
            };
            let per_gb = priced
                .as_ref()
                .and_then(|p| p.retail.as_ref())
                .and_then(|r| r.mirror_storage());
            Ok(json!({
                "headroom": estimate::mirror_headroom(units, false, used, per_gb),
                "note": "monthly_charge is an extra charge for storage over the free allowance. It is empty without a region.",
                "figures": [facts::MIRROR_FREE_TB_PER_CU, facts::GB_PER_TB],
            }))
        }
        "data_movement" => {
            let incremental = req.incremental.unwrap_or(false);
            let hours = need(Some(req.copy_hours.unwrap_or(0.0)), "copy_hours")?;
            let throughput = if hours > 0.0 {
                need(req.throughput, "throughput")?
            } else {
                0.0
            };
            let runs = need(Some(req.activity_runs.unwrap_or(0.0)), "activity_runs")?;
            let cu = estimate::copy_cu_seconds(hours, throughput, incremental)
                + estimate::orchestration_cu_seconds(runs);
            let priced = if price_asked {
                Some(price.await?)
            } else {
                None
            };
            let rate = if incremental {
                facts::COPY_INCREMENTAL_CU_HOURS
            } else {
                facts::COPY_FULL_CU_HOURS
            };
            shared::usage_json(
                cu,
                req.sku.as_deref(),
                priced.as_ref(),
                &[rate, facts::ORCHESTRATION_CU_HOURS],
            )
        }
        other => Err(format!(
            "unknown kind `{other}`; use reservation, on_demand, copilot, mirroring or data_movement"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run<T>(f: impl std::future::Future<Output = Result<T, String>>) -> Result<T, String> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(f)
    }

    fn estimate(body: Value) -> Result<Value, String> {
        let req = serde_json::from_value(body).unwrap();
        run(handle_cost_estimate(req)).map(|t| serde_json::from_str(&t).unwrap())
    }

    #[test]
    fn estimates_name_what_is_missing() {
        let v = estimate(json!({"kind": "copilot", "input_tokens": 2000, "output_tokens": 500}))
            .unwrap();
        assert_eq!(v["estimated_cu_seconds"], 400.0);
        assert_eq!(v["list_value"], Value::Null);
        let e = estimate(json!({"kind": "mirroring", "sku": "F2"})).unwrap_err();
        assert!(e.contains("used_gb"));
        assert!(estimate(json!({"kind": "pause"})).is_err());
        let v = estimate(json!({"kind": "reservation", "sku": "F64", "sample": true})).unwrap();
        assert_eq!(v["rows"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn health_returns_the_query_until_it_gets_rows() {
        let ask = |v: Value| run(handle_capacity_health(serde_json::from_value(v).unwrap()));
        assert!(
            ask(json!({"table": "events"}))
                .unwrap()
                .contains("health_kql")
        );
        assert!(
            ask(json!({"sample": true}))
                .unwrap()
                .contains("InteractiveDelay")
        );
        assert!(ask(json!({})).is_err());
        let e = ask(json!({"events_csv": "a,b\n1,2"})).unwrap_err();
        assert!(e.contains("capacityId"));
    }

    #[test]
    fn chargeback_shares_the_sample_price() {
        let req = serde_json::from_value(json!({"sample": true, "paid": 100.0, "sku": "F64"}));
        let v: Value =
            serde_json::from_str(&run(handle_chargeback(req.unwrap())).unwrap()).unwrap();
        assert!(v["used_pct_of_capacity"].as_f64().unwrap() < 100.0);
        assert!(v["note"].as_str().unwrap().contains("not extra charges"));
    }
}
