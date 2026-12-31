//! Microsoft Fabric F-SKU capacity metrics, throttling analysis, right-sizing
//! recommendations, and workspace/domain chargeback reporting.
//!
//! Pure, deterministic calculations over capacity window samples and per-item
//! CU usage records, with Markdown, CSV, and JSON formatters.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::capacity::price::{CuPrice, PriceSource, format_amount};
use crate::export::{csv_field, md_cell};

/// Standard hours in a billing month (`365 * 24 / 12 = 730`).
pub const HOURS_PER_MONTH: f64 = 730.0;
/// Microsoft Fabric F-SKU tiers (`F2` through `F2048`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum CapacitySku {
    F2,
    F4,
    F8,
    F16,
    F32,
    F64,
    F128,
    F256,
    F512,
    F1024,
    F2048,
}

impl CapacitySku {
    /// All supported F-SKU tiers ordered from smallest to largest.
    pub const ALL: &'static [CapacitySku] = &[
        Self::F2,
        Self::F4,
        Self::F8,
        Self::F16,
        Self::F32,
        Self::F64,
        Self::F128,
        Self::F256,
        Self::F512,
        Self::F1024,
        Self::F2048,
    ];

    /// Capacity Unit (CU) limit for this SKU.
    pub fn cu_limit(self) -> u32 {
        match self {
            Self::F2 => 2,
            Self::F4 => 4,
            Self::F8 => 8,
            Self::F16 => 16,
            Self::F32 => 32,
            Self::F64 => 64,
            Self::F128 => 128,
            Self::F256 => 256,
            Self::F512 => 512,
            Self::F1024 => 1024,
            Self::F2048 => 2048,
        }
    }

    /// Display label (`"F2"` .. `"F2048"`).
    pub fn label(self) -> &'static str {
        match self {
            Self::F2 => "F2",
            Self::F4 => "F4",
            Self::F8 => "F8",
            Self::F16 => "F16",
            Self::F32 => "F32",
            Self::F64 => "F64",
            Self::F128 => "F128",
            Self::F256 => "F256",
            Self::F512 => "F512",
            Self::F1024 => "F1024",
            Self::F2048 => "F2048",
        }
    }

    /// Pay-as-you-go cost of a month at `active_hours_per_day` (clamped to
    /// `0.0..=24.0`).
    pub fn monthly_payg(self, price: &CuPrice, active_hours_per_day: f64) -> f64 {
        let ratio = active_hours_per_day.clamp(0.0, 24.0) / 24.0;
        f64::from(self.cu_limit()) * price.per_cu_hour * HOURS_PER_MONTH * ratio
    }

    /// A month of a reservation, which is billed whether or not the capacity
    /// runs.
    pub fn monthly_reserved(self, per_cu_hour: f64) -> f64 {
        f64::from(self.cu_limit()) * per_cu_hour * HOURS_PER_MONTH
    }

    /// Smallest F-SKU whose CU limit satisfies `required_cu` (caps at `F2048`).
    pub fn for_cu_requirement(required_cu: f64) -> Self {
        for &sku in Self::ALL {
            if f64::from(sku.cu_limit()) >= required_cu {
                return sku;
            }
        }
        Self::F2048
    }

    /// Next larger F-SKU tier, if one exists.
    pub fn next_larger(self) -> Option<Self> {
        let idx = Self::ALL.iter().position(|&s| s == self)?;
        Self::ALL.get(idx + 1).copied()
    }

    /// Next smaller F-SKU tier, if one exists.
    pub fn next_smaller(self) -> Option<Self> {
        let idx = Self::ALL.iter().position(|&s| s == self)?;
        idx.checked_sub(1).and_then(|i| Self::ALL.get(i).copied())
    }
}

/// One time-window observation from the Fabric Capacity Metrics app.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CapacityWindowSample {
    pub timestamp: DateTime<Utc>,
    pub interactive_cu_pct: f64,
    pub background_cu_pct: f64,
    pub smoothing_cu_pct: f64,
    pub burst_cu_pct: f64,
    pub throttled_ops: u64,
    pub rejected_ops: u64,
}

impl CapacityWindowSample {
    /// Combined CU utilization percentage across interactive, background,
    /// smoothing, and bursting buckets.
    pub fn total_cu_pct(&self) -> f64 {
        self.interactive_cu_pct + self.background_cu_pct + self.smoothing_cu_pct + self.burst_cu_pct
    }
}

/// Per-item CU consumption and OneLake storage footprint for chargeback and
/// top-consumer attribution.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ItemCuUsage {
    pub workspace_id: String,
    pub workspace_name: String,
    pub domain: Option<String>,
    pub item_id: String,
    pub item_name: String,
    pub item_type: String,
    pub user_principal: String,
    pub interactive_cu_sec: f64,
    pub background_cu_sec: f64,
    pub storage_gb: f64,
}

impl ItemCuUsage {
    pub fn total_cu_sec(&self) -> f64 {
        self.interactive_cu_sec + self.background_cu_sec
    }
}

/// Input bundle for capacity metrics, right-sizing, and chargeback analysis.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CapacityMetricsInput {
    pub capacity_name: String,
    pub current_sku: CapacitySku,
    pub samples: Vec<CapacityWindowSample>,
    pub item_usage: Vec<ItemCuUsage>,
    /// What a CU hour costs in the capacity's region. Without it the report
    /// has no money figures.
    #[serde(default)]
    pub price: Option<CuPrice>,
    /// A CU hour of a one-year reservation, in the currency of `price`.
    #[serde(default)]
    pub reserved_per_cu_hour: Option<f64>,
    /// OneLake storage per GB-month, in the currency of `price`.
    #[serde(default, alias = "onelake_storage_usd_per_gb_month")]
    pub storage_per_gb_month: Option<f64>,
    /// Average active hours per day when pausing PayG capacity off-hours (default `24.0`).
    pub active_hours_per_day: Option<f64>,
}

/// Severity of a throttling or rejection window.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThrottlingSeverity {
    /// Utilization exceeded 100% or interactive delay occurred, with 0 rejections.
    Delay,
    /// Interactive or background operations were rejected.
    Rejection,
}

impl ThrottlingSeverity {
    pub fn label(self) -> &'static str {
        match self {
            Self::Delay => "Delay",
            Self::Rejection => "Rejection",
        }
    }
}

/// A window exhibiting throttling, rejection, or sustained >100% CU pressure.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ThrottlingWindow {
    pub timestamp: DateTime<Utc>,
    pub total_cu_pct: f64,
    pub throttled_ops: u64,
    pub rejected_ops: u64,
    pub severity: ThrottlingSeverity,
}

/// Ranked CU consumer (item or user principal).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TopConsumer {
    pub name: String,
    pub subtitle: String,
    pub total_cu_sec: f64,
    pub interactive_cu_sec: f64,
    pub background_cu_sec: f64,
    pub share_pct: f64,
}

/// Recommended SKU change direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RightSizingAction {
    ScaleUp,
    ScaleDown,
    Keep,
}

impl RightSizingAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::ScaleUp => "Scale Up",
            Self::ScaleDown => "Scale Down",
            Self::Keep => "Keep Current SKU",
        }
    }
}

/// Recommended Azure purchasing model.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PurchaseModel {
    PayAsYouGo,
    ReservedInstance,
}

impl PurchaseModel {
    pub fn label(self) -> &'static str {
        match self {
            Self::PayAsYouGo => "Pay-As-You-Go",
            Self::ReservedInstance => "1-Year Reserved Instance",
        }
    }
}

/// F-SKU right-sizing and PayG vs. Reserved Instance cost recommendation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RightSizingRecommendation {
    pub current_sku: CapacitySku,
    pub recommended_sku: CapacitySku,
    pub action: RightSizingAction,
    pub reason: String,
    /// Money is in the currency of the report's `price`; `None` when the
    /// price it needs is unknown.
    pub current_monthly_payg: Option<f64>,
    pub recommended_monthly_payg: Option<f64>,
    pub recommended_monthly_reserved: Option<f64>,
    /// `None` without both prices.
    pub recommended_purchase_model: Option<PurchaseModel>,
    pub break_even_hours_per_day: Option<f64>,
    pub estimated_monthly_savings: Option<f64>,
}

/// Per-workspace or per-domain compute + OneLake storage chargeback row.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChargebackRow {
    pub scope_id: String,
    pub scope_name: String,
    pub domain: String,
    pub total_cu_sec: f64,
    pub cu_share_pct: f64,
    pub compute_cost: Option<f64>,
    pub storage_gb: f64,
    pub storage_cost: Option<f64>,
    /// `None` unless both parts are known.
    pub total_cost: Option<f64>,
}

/// Full capacity metrics, throttling, right-sizing, and chargeback report.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CapacityMetricsReport {
    pub capacity_name: String,
    pub current_sku: CapacitySku,
    pub sample_count: usize,
    pub peak_cu_pct: f64,
    pub avg_cu_pct: f64,
    pub p95_cu_pct: f64,
    pub peak_interactive_cu_pct: f64,
    pub peak_background_cu_pct: f64,
    pub total_throttled_ops: u64,
    pub total_rejected_ops: u64,
    pub throttling_windows: Vec<ThrottlingWindow>,
    pub top_items: Vec<TopConsumer>,
    pub top_users: Vec<TopConsumer>,
    pub right_sizing: RightSizingRecommendation,
    pub chargeback_by_workspace: Vec<ChargebackRow>,
    pub chargeback_by_domain: Vec<ChargebackRow>,
    /// The price behind every amount, with its currency and source.
    pub price: Option<CuPrice>,
    pub total_compute_cost: Option<f64>,
    pub total_storage_cost: Option<f64>,
    pub total_cost: Option<f64>,
}

/// `a + b` when both are known.
fn sum(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    Some(a? + b?)
}

/// Analyze Fabric capacity window samples and item CU usage into a full report.
pub fn analyze_capacity_metrics(input: &CapacityMetricsInput) -> CapacityMetricsReport {
    let active_hours = input.active_hours_per_day.unwrap_or(24.0).clamp(0.0, 24.0);
    let usable = |p: f64| p.is_finite() && p > 0.0;
    let price = input.price.as_ref().filter(|p| usable(p.per_cu_hour));
    // The other prices have no currency of their own.
    let reserved = input
        .reserved_per_cu_hour
        .filter(|p| usable(*p) && price.is_some());
    let storage_rate = input
        .storage_per_gb_month
        .filter(|p| p.is_finite() && *p >= 0.0 && price.is_some());

    let mut totals: Vec<f64> = input.samples.iter().map(|s| s.total_cu_pct()).collect();
    totals.sort_by(|a, b| a.total_cmp(b));

    let sample_count = input.samples.len();
    let peak_cu_pct = totals.last().copied().unwrap_or(0.0);
    let avg_cu_pct = if sample_count == 0 {
        0.0
    } else {
        totals.iter().sum::<f64>() / sample_count as f64
    };
    let p95_cu_pct = percentile(&totals, 0.95);
    let peak_interactive_cu_pct = input
        .samples
        .iter()
        .map(|s| s.interactive_cu_pct)
        .fold(0.0_f64, f64::max);
    let peak_background_cu_pct = input
        .samples
        .iter()
        .map(|s| s.background_cu_pct)
        .fold(0.0_f64, f64::max);

    let mut total_throttled_ops = 0_u64;
    let mut total_rejected_ops = 0_u64;
    let mut throttling_windows = Vec::new();
    for s in &input.samples {
        total_throttled_ops = total_throttled_ops.saturating_add(s.throttled_ops);
        total_rejected_ops = total_rejected_ops.saturating_add(s.rejected_ops);
        let total_pct = s.total_cu_pct();
        if s.rejected_ops > 0 || s.throttled_ops > 0 || total_pct >= 100.0 {
            let severity = if s.rejected_ops > 0 {
                ThrottlingSeverity::Rejection
            } else {
                ThrottlingSeverity::Delay
            };
            throttling_windows.push(ThrottlingWindow {
                timestamp: s.timestamp,
                total_cu_pct: total_pct,
                throttled_ops: s.throttled_ops,
                rejected_ops: s.rejected_ops,
                severity,
            });
        }
    }
    throttling_windows.sort_by_key(|w| w.timestamp);

    let right_sizing = build_right_sizing(
        input.current_sku,
        peak_cu_pct,
        p95_cu_pct,
        avg_cu_pct,
        total_throttled_ops,
        total_rejected_ops,
        Prices {
            price,
            reserved,
            active_hours_per_day: active_hours,
        },
    );

    let total_cu_sec: f64 = input.item_usage.iter().map(|i| i.total_cu_sec()).sum();

    let top_items = build_top_items(&input.item_usage, total_cu_sec);
    let top_users = build_top_users(&input.item_usage, total_cu_sec);

    let current_compute_pool = price.map(|p| input.current_sku.monthly_payg(p, active_hours));
    let chargeback_by_workspace = build_workspace_chargeback(
        &input.item_usage,
        total_cu_sec,
        current_compute_pool,
        storage_rate,
    );
    let chargeback_by_domain = build_domain_chargeback(
        &input.item_usage,
        total_cu_sec,
        current_compute_pool,
        storage_rate,
    );

    let total_storage_cost = storage_rate.map(|rate| {
        chargeback_by_workspace
            .iter()
            .map(|r| r.storage_gb)
            .sum::<f64>()
            * rate
    });
    let total_compute_cost = if input.item_usage.is_empty() {
        current_compute_pool
    } else {
        chargeback_by_workspace.iter().map(|r| r.compute_cost).sum()
    };
    let total_cost = sum(total_compute_cost, total_storage_cost);

    CapacityMetricsReport {
        capacity_name: input.capacity_name.clone(),
        current_sku: input.current_sku,
        sample_count,
        peak_cu_pct,
        avg_cu_pct,
        p95_cu_pct,
        peak_interactive_cu_pct,
        peak_background_cu_pct,
        total_throttled_ops,
        total_rejected_ops,
        throttling_windows,
        top_items,
        top_users,
        right_sizing,
        chargeback_by_workspace,
        chargeback_by_domain,
        price: price.cloned(),
        total_compute_cost,
        total_storage_cost,
        total_cost,
    }
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * p.clamp(0.0, 1.0)).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

/// What the money figures of a recommendation are made from.
struct Prices<'a> {
    price: Option<&'a CuPrice>,
    reserved: Option<f64>,
    active_hours_per_day: f64,
}

fn build_right_sizing(
    current: CapacitySku,
    peak_cu_pct: f64,
    p95_cu_pct: f64,
    avg_cu_pct: f64,
    total_throttled_ops: u64,
    total_rejected_ops: u64,
    prices: Prices,
) -> RightSizingRecommendation {
    let current_cu = f64::from(current.cu_limit());
    // Target ~75% P95 headroom and avoid rejections.
    let (recommended_sku, action, reason) = if total_rejected_ops > 0 || p95_cu_pct >= 95.0 {
        let required_cu = current_cu * (peak_cu_pct.max(p95_cu_pct) / 75.0);
        let candidate = CapacitySku::for_cu_requirement(required_cu)
            .max(current.next_larger().unwrap_or(current));
        let act = if candidate > current {
            RightSizingAction::ScaleUp
        } else {
            RightSizingAction::Keep
        };
        (
            candidate,
            act,
            format!(
                "Observed {total_rejected_ops} rejected ops, {total_throttled_ops} throttled ops, P95 {p95_cu_pct:.1}% / peak {peak_cu_pct:.1}% CU; scaling to {} restores ~25% headroom.",
                candidate.label()
            ),
        )
    } else if total_throttled_ops > 0 || peak_cu_pct >= 100.0 {
        let candidate = current.next_larger().unwrap_or(current);
        let act = if candidate > current {
            RightSizingAction::ScaleUp
        } else {
            RightSizingAction::Keep
        };
        (
            candidate,
            act,
            format!(
                "Observed {total_throttled_ops} throttled ops and peak {peak_cu_pct:.1}% CU; stepping up to {} removes interactive delay risk.",
                candidate.label()
            ),
        )
    } else if peak_cu_pct > 0.0 && peak_cu_pct < 40.0 && avg_cu_pct < 25.0 {
        let required_cu = (current_cu * (peak_cu_pct / 75.0)).max(2.0);
        let candidate = CapacitySku::for_cu_requirement(required_cu).min(current);
        let act = if candidate < current {
            RightSizingAction::ScaleDown
        } else {
            RightSizingAction::Keep
        };
        (
            candidate,
            act,
            format!(
                "Peak utilization is {peak_cu_pct:.1}% (avg {avg_cu_pct:.1}%) with zero throttling; downsizing to {} preserves headroom while reducing spend.",
                candidate.label()
            ),
        )
    } else {
        (
            current,
            RightSizingAction::Keep,
            format!(
                "Utilization is balanced (avg {avg_cu_pct:.1}%, P95 {p95_cu_pct:.1}%, peak {peak_cu_pct:.1}%) with zero throttling."
            ),
        )
    };

    let payg = |sku: CapacitySku| {
        prices
            .price
            .map(|p| sku.monthly_payg(p, prices.active_hours_per_day))
    };
    let current_monthly_payg = payg(current);
    let recommended_monthly_payg = payg(recommended_sku);
    let recommended_monthly_reserved = prices.reserved.map(|r| recommended_sku.monthly_reserved(r));
    let break_even_hours_per_day = prices
        .price
        .zip(prices.reserved)
        .map(|(p, reserved)| 24.0 * reserved / p.per_cu_hour);
    let recommended_purchase_model = recommended_monthly_payg
        .zip(recommended_monthly_reserved)
        .map(|(payg, reserved)| {
            if reserved < payg {
                PurchaseModel::ReservedInstance
            } else {
                PurchaseModel::PayAsYouGo
            }
        });
    let estimated_monthly_savings =
        current_monthly_payg
            .zip(recommended_monthly_payg)
            .map(|(now, payg)| {
                now - recommended_monthly_reserved.map_or(payg, |reserved| reserved.min(payg))
            });

    RightSizingRecommendation {
        current_sku: current,
        recommended_sku,
        action,
        reason,
        current_monthly_payg,
        recommended_monthly_payg,
        recommended_monthly_reserved,
        recommended_purchase_model,
        break_even_hours_per_day,
        estimated_monthly_savings,
    }
}

fn build_top_items(usage: &[ItemCuUsage], total_cu_sec: f64) -> Vec<TopConsumer> {
    let mut by_item: BTreeMap<(String, String, String, String), (f64, f64)> = BTreeMap::new();
    for u in usage {
        let entry = by_item
            .entry((
                u.item_id.clone(),
                u.item_name.clone(),
                u.item_type.clone(),
                u.workspace_name.clone(),
            ))
            .or_insert((0.0, 0.0));
        entry.0 += u.interactive_cu_sec;
        entry.1 += u.background_cu_sec;
    }

    let mut out: Vec<TopConsumer> = by_item
        .into_iter()
        .map(
            |((_, item_name, item_type, ws_name), (interactive, background))| {
                let total = interactive + background;
                let share = if total_cu_sec > 0.0 {
                    (total / total_cu_sec) * 100.0
                } else {
                    0.0
                };
                TopConsumer {
                    name: item_name,
                    subtitle: format!("{item_type} ({ws_name})"),
                    total_cu_sec: total,
                    interactive_cu_sec: interactive,
                    background_cu_sec: background,
                    share_pct: share,
                }
            },
        )
        .collect();
    out.sort_by(|a, b| {
        b.total_cu_sec
            .total_cmp(&a.total_cu_sec)
            .then_with(|| a.name.cmp(&b.name))
    });
    out.truncate(10);
    out
}

fn build_top_users(usage: &[ItemCuUsage], total_cu_sec: f64) -> Vec<TopConsumer> {
    let mut by_user: BTreeMap<String, (f64, f64, usize)> = BTreeMap::new();
    for u in usage {
        let key = if u.user_principal.trim().is_empty() {
            "Unattributed".to_string()
        } else {
            u.user_principal.clone()
        };
        let entry = by_user.entry(key).or_insert((0.0, 0.0, 0));
        entry.0 += u.interactive_cu_sec;
        entry.1 += u.background_cu_sec;
        entry.2 += 1;
    }

    let mut out: Vec<TopConsumer> = by_user
        .into_iter()
        .map(|(user, (interactive, background, items))| {
            let total = interactive + background;
            let share = if total_cu_sec > 0.0 {
                (total / total_cu_sec) * 100.0
            } else {
                0.0
            };
            TopConsumer {
                name: user,
                subtitle: format!("{items} item(s)"),
                total_cu_sec: total,
                interactive_cu_sec: interactive,
                background_cu_sec: background,
                share_pct: share,
            }
        })
        .collect();
    out.sort_by(|a, b| {
        b.total_cu_sec
            .total_cmp(&a.total_cu_sec)
            .then_with(|| a.name.cmp(&b.name))
    });
    out.truncate(10);
    out
}

fn build_workspace_chargeback(
    usage: &[ItemCuUsage],
    total_cu_sec: f64,
    compute_pool: Option<f64>,
    storage_rate: Option<f64>,
) -> Vec<ChargebackRow> {
    let mut by_ws: BTreeMap<String, (String, String, f64, f64)> = BTreeMap::new();
    for u in usage {
        let domain = u
            .domain
            .as_deref()
            .filter(|d| !d.trim().is_empty())
            .unwrap_or("Unassigned")
            .to_string();
        let entry = by_ws
            .entry(u.workspace_id.clone())
            .or_insert_with(|| (u.workspace_name.clone(), domain, 0.0, 0.0));
        entry.2 += u.total_cu_sec();
        entry.3 += u.storage_gb.max(0.0);
    }

    let mut rows: Vec<ChargebackRow> = by_ws
        .into_iter()
        .map(|(ws_id, (ws_name, domain, cu_sec, storage_gb))| {
            let share = if total_cu_sec > 0.0 {
                cu_sec / total_cu_sec
            } else {
                0.0
            };
            let compute_cost = compute_pool.map(|pool| pool * share);
            let storage_cost = storage_rate.map(|rate| storage_gb * rate);
            ChargebackRow {
                scope_id: ws_id,
                scope_name: ws_name,
                domain,
                total_cu_sec: cu_sec,
                cu_share_pct: share * 100.0,
                compute_cost,
                storage_gb,
                storage_cost,
                total_cost: sum(compute_cost, storage_cost),
            }
        })
        .collect();
    rows.sort_by(|a, b| {
        let cost = |r: &ChargebackRow| r.total_cost.unwrap_or(0.0);
        cost(b)
            .total_cmp(&cost(a))
            .then_with(|| b.total_cu_sec.total_cmp(&a.total_cu_sec))
            .then_with(|| a.scope_name.cmp(&b.scope_name))
    });
    rows
}

fn build_domain_chargeback(
    usage: &[ItemCuUsage],
    total_cu_sec: f64,
    compute_pool: Option<f64>,
    storage_rate: Option<f64>,
) -> Vec<ChargebackRow> {
    let mut by_domain: BTreeMap<String, (f64, f64)> = BTreeMap::new();
    for u in usage {
        let domain = u
            .domain
            .as_deref()
            .filter(|d| !d.trim().is_empty())
            .unwrap_or("Unassigned")
            .to_string();
        let entry = by_domain.entry(domain).or_insert((0.0, 0.0));
        entry.0 += u.total_cu_sec();
        entry.1 += u.storage_gb.max(0.0);
    }

    let mut rows: Vec<ChargebackRow> = by_domain
        .into_iter()
        .map(|(domain, (cu_sec, storage_gb))| {
            let share = if total_cu_sec > 0.0 {
                cu_sec / total_cu_sec
            } else {
                0.0
            };
            let compute_cost = compute_pool.map(|pool| pool * share);
            let storage_cost = storage_rate.map(|rate| storage_gb * rate);
            ChargebackRow {
                scope_id: domain.clone(),
                scope_name: domain.clone(),
                domain,
                total_cu_sec: cu_sec,
                cu_share_pct: share * 100.0,
                compute_cost,
                storage_gb,
                storage_cost,
                total_cost: sum(compute_cost, storage_cost),
            }
        })
        .collect();
    rows.sort_by(|a, b| {
        let cost = |r: &ChargebackRow| r.total_cost.unwrap_or(0.0);
        cost(b)
            .total_cmp(&cost(a))
            .then_with(|| b.total_cu_sec.total_cmp(&a.total_cu_sec))
            .then_with(|| a.scope_name.cmp(&b.scope_name))
    });
    rows
}

impl CapacityMetricsReport {
    /// `1,234.50 EUR`, or `unknown` without the price it needs.
    fn amount(&self, amount: Option<f64>) -> String {
        match (amount, &self.price) {
            (Some(amount), Some(price)) => format_amount(amount, &price.currency),
            _ => "unknown".to_string(),
        }
    }

    /// Render a Markdown summary with throttling, right-sizing, top consumers, and chargeback tables.
    pub fn to_markdown(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "# Fabric Capacity Metrics — {} ({})\n\n",
            md_cell(&self.capacity_name),
            self.current_sku.label()
        ));
        out.push_str(&format!(
            "- **Samples:** {} | **Avg CU:** {:.1}% | **P95 CU:** {:.1}% | **Peak CU:** {:.1}%\n",
            self.sample_count, self.avg_cu_pct, self.p95_cu_pct, self.peak_cu_pct
        ));
        out.push_str(&format!(
            "- **Throttled ops:** {} | **Rejected ops:** {} | **Throttling windows:** {}\n",
            self.total_throttled_ops,
            self.total_rejected_ops,
            self.throttling_windows.len()
        ));
        out.push_str(&format!(
            "- **Right-sizing:** {} → **{}**\n",
            self.right_sizing.action.label(),
            self.right_sizing.recommended_sku.label(),
        ));
        match &self.price {
            Some(price) => {
                let source = match &price.source {
                    PriceSource::Entered => "entered".to_string(),
                    PriceSource::RetailApi { fetched_at } => {
                        format!("Azure list price read {}", fetched_at.format("%Y-%m-%d"))
                    }
                };
                out.push_str(&format!(
                    "- **Price:** {} {} per CU hour {}({source})\n",
                    price.per_cu_hour,
                    md_cell(&price.currency),
                    if price.region.is_empty() {
                        String::new()
                    } else {
                        format!("in {} ", md_cell(&price.region))
                    },
                ));
                out.push_str(&format!(
                    "- **Monthly cost:** pay-as-you-go {}, one-year reservation {}, savings {}\n",
                    self.amount(self.right_sizing.recommended_monthly_payg),
                    self.amount(self.right_sizing.recommended_monthly_reserved),
                    self.amount(self.right_sizing.estimated_monthly_savings),
                ));
                if let (Some(model), Some(hours)) = (
                    self.right_sizing.recommended_purchase_model,
                    self.right_sizing.break_even_hours_per_day,
                ) {
                    out.push_str(&format!(
                        "- **Cheaper:** {} (break-even {hours:.1} hours a day)\n",
                        model.label()
                    ));
                }
            }
            None => out.push_str(
                "- **Price:** unknown, so no costs are shown. Give the price of a CU hour in this capacity's region.\n",
            ),
        }
        out.push_str(&format!(
            "- **Rationale:** {}\n\n",
            md_cell(&self.right_sizing.reason)
        ));

        if !self.top_items.is_empty() {
            out.push_str("## Top CU-Burning Items\n\n");
            out.push_str(
                "| Item | Context | Interactive CU-s | Background CU-s | Total CU-s | Share |\n",
            );
            out.push_str("| --- | --- | ---: | ---: | ---: | ---: |\n");
            for item in &self.top_items {
                out.push_str(&format!(
                    "| {} | {} | {:.1} | {:.1} | {:.1} | {:.1}% |\n",
                    md_cell(&item.name),
                    md_cell(&item.subtitle),
                    item.interactive_cu_sec,
                    item.background_cu_sec,
                    item.total_cu_sec,
                    item.share_pct
                ));
            }
            out.push('\n');
        }

        if !self.chargeback_by_workspace.is_empty() {
            out.push_str("## Workspace Chargeback\n\n");
            out.push_str(
                "| Workspace | Domain | CU Share | Compute | Storage (GB) | Storage | Total |\n",
            );
            out.push_str("| --- | --- | ---: | ---: | ---: | ---: | ---: |\n");
            for row in &self.chargeback_by_workspace {
                out.push_str(&format!(
                    "| {} | {} | {:.1}% | {} | {:.2} | {} | {} |\n",
                    md_cell(&row.scope_name),
                    md_cell(&row.domain),
                    row.cu_share_pct,
                    self.amount(row.compute_cost),
                    row.storage_gb,
                    self.amount(row.storage_cost),
                    self.amount(row.total_cost)
                ));
            }
            out.push('\n');
        }

        out
    }

    /// Render the workspace chargeback table as RFC 4180 CSV. A cost whose
    /// price is unknown is an empty cell.
    pub fn to_csv(&self) -> String {
        let money = |v: Option<f64>| v.map(|v| format!("{v:.2}")).unwrap_or_default();
        let currency = self.price.as_ref().map_or("", |p| p.currency.as_str());
        let mut out = String::from(
            "capacity_name,current_sku,workspace_id,workspace_name,domain,total_cu_sec,cu_share_pct,compute_cost,storage_gb,storage_cost,total_cost,currency\r\n",
        );
        for row in &self.chargeback_by_workspace {
            let cols = [
                csv_field(&self.capacity_name),
                csv_field(self.current_sku.label()),
                csv_field(&row.scope_id),
                csv_field(&row.scope_name),
                csv_field(&row.domain),
                format!("{:.2}", row.total_cu_sec),
                format!("{:.2}", row.cu_share_pct),
                money(row.compute_cost),
                format!("{:.2}", row.storage_gb),
                money(row.storage_cost),
                money(row.total_cost),
                csv_field(currency),
            ];
            out.push_str(&cols.join(","));
            out.push_str("\r\n");
        }
        out
    }

    /// Render the full report as pretty-printed JSON.
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".to_string())
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn ts(hour: u32, min: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 6, 15, hour, min, 0).unwrap()
    }

    /// A price that is not East US 2's, in another currency.
    fn price() -> CuPrice {
        CuPrice {
            per_cu_hour: 0.2,
            currency: "EUR".into(),
            region: "westeurope".into(),
            source: PriceSource::Entered,
        }
    }

    #[test]
    fn sku_limits_and_pricing_scale_with_size() {
        let price = price();
        for pair in CapacitySku::ALL.windows(2) {
            assert_eq!(pair[1].cu_limit(), pair[0].cu_limit() * 2);
            assert!(pair[1].monthly_payg(&price, 24.0) > pair[0].monthly_payg(&price, 24.0));
        }
        assert_eq!(CapacitySku::F64.cu_limit(), 64);
        assert_eq!(CapacitySku::for_cu_requirement(50.0), CapacitySku::F64);
        assert_eq!(CapacitySku::for_cu_requirement(5000.0), CapacitySku::F2048);
        assert!((CapacitySku::F64.monthly_payg(&price, 12.0) - 64.0 * 0.2 * 365.0).abs() < 1e-6);
    }

    #[test]
    fn scale_up_triggered_on_rejections_and_chargeback_sums_accurately() {
        let input = CapacityMetricsInput {
            capacity_name: "prod-fabric-eastus".into(),
            current_sku: CapacitySku::F32,
            samples: vec![
                CapacityWindowSample {
                    timestamp: ts(9, 0),
                    interactive_cu_pct: 55.0,
                    background_cu_pct: 30.0,
                    smoothing_cu_pct: 5.0,
                    burst_cu_pct: 0.0,
                    throttled_ops: 0,
                    rejected_ops: 0,
                },
                CapacityWindowSample {
                    timestamp: ts(9, 5),
                    interactive_cu_pct: 70.0,
                    background_cu_pct: 40.0,
                    smoothing_cu_pct: 10.0,
                    burst_cu_pct: 15.0,
                    throttled_ops: 12,
                    rejected_ops: 3,
                },
            ],
            item_usage: vec![
                ItemCuUsage {
                    workspace_id: "ws-fin".into(),
                    workspace_name: "Finance Prod".into(),
                    domain: Some("Finance".into()),
                    item_id: "sm-1".into(),
                    item_name: "Executive P&L".into(),
                    item_type: "SemanticModel".into(),
                    user_principal: "alice@contoso.com".into(),
                    interactive_cu_sec: 600.0,
                    background_cu_sec: 150.0,
                    storage_gb: 200.0,
                },
                ItemCuUsage {
                    workspace_id: "ws-eng".into(),
                    workspace_name: "Data Eng".into(),
                    domain: Some("Engineering".into()),
                    item_id: "nb-1".into(),
                    item_name: "Silver Transform".into(),
                    item_type: "Notebook".into(),
                    user_principal: "svc-etl@contoso.com".into(),
                    interactive_cu_sec: 50.0,
                    background_cu_sec: 200.0,
                    storage_gb: 1000.0,
                },
            ],
            price: Some(price()),
            reserved_per_cu_hour: Some(0.12),
            storage_per_gb_month: Some(0.03),
            active_hours_per_day: Some(24.0),
        };

        let report = analyze_capacity_metrics(&input);
        assert_eq!(report.total_throttled_ops, 12);
        assert_eq!(report.total_rejected_ops, 3);
        assert_eq!(report.throttling_windows.len(), 1);
        assert_eq!(
            report.throttling_windows[0].severity,
            ThrottlingSeverity::Rejection
        );
        assert_eq!(report.right_sizing.action, RightSizingAction::ScaleUp);
        assert_eq!(report.right_sizing.recommended_sku, CapacitySku::F64);
        assert_eq!(
            report.right_sizing.recommended_purchase_model,
            Some(PurchaseModel::ReservedInstance)
        );
        assert_eq!(report.top_items[0].name, "Executive P&L");
        assert!((report.top_items[0].share_pct - 75.0).abs() < 0.01);
        assert_eq!(report.chargeback_by_workspace.len(), 2);
        assert_eq!(report.chargeback_by_domain.len(), 2);

        let expected_compute = 32.0 * 0.2 * HOURS_PER_MONTH;
        assert!((report.total_compute_cost.unwrap() - expected_compute).abs() < 0.01);
        assert!((report.total_storage_cost.unwrap() - 1200.0 * 0.03).abs() < 0.01);
        assert!((report.right_sizing.break_even_hours_per_day.unwrap() - 14.4).abs() < 1e-6);

        let md = report.to_markdown().replace("\r\n", "\n");
        assert!(md.contains("prod-fabric-eastus"));
        assert!(md.contains("Scale Up"));
        assert!(md.contains("Executive P&amp;L"));

        let csv = report.to_csv().replace("\r\n", "\n");
        assert!(csv.contains("Finance Prod"));
        assert!(csv.contains("Data Eng"));

        let json: serde_json::Value = serde_json::from_str(&report.to_json()).unwrap();
        assert_eq!(json["right_sizing"]["recommended_sku"], "F64");

        // Every amount names the currency of the price it came from.
        assert_eq!(json["price"]["currency"], "EUR");
        assert!(md.contains("EUR") && !md.contains('$'));
        assert!(csv.lines().skip(1).all(|line| line.ends_with(",EUR")));

        let mut unpriced = input;
        unpriced.price = None;
        let report = analyze_capacity_metrics(&unpriced);
        assert_eq!(report.total_cost, None);
        assert_eq!(report.right_sizing.recommended_monthly_payg, None);
        assert_eq!(report.right_sizing.recommended_sku, CapacitySku::F64);
        assert!(report.to_markdown().contains("no costs are shown"));
        assert_eq!(report.chargeback_by_workspace[0].scope_name, "Finance Prod");
    }

    #[test]
    fn an_input_saved_before_prices_had_a_region_still_reads() {
        let input: CapacityMetricsInput = serde_json::from_str(
            r#"{"capacity_name":"c","current_sku":"F2","samples":[],"item_usage":[],
                "onelake_storage_usd_per_gb_month":0.03,"active_hours_per_day":null}"#,
        )
        .unwrap();
        assert_eq!(input.price, None);
        assert_eq!(input.storage_per_gb_month, Some(0.03));
    }

    #[test]
    fn scale_down_and_payg_preferred_for_part_time_dev_capacity() {
        let input = CapacityMetricsInput {
            capacity_name: "dev-fabric".into(),
            current_sku: CapacitySku::F16,
            samples: vec![CapacityWindowSample {
                timestamp: ts(10, 0),
                interactive_cu_pct: 10.0,
                background_cu_pct: 8.0,
                smoothing_cu_pct: 0.0,
                burst_cu_pct: 0.0,
                throttled_ops: 0,
                rejected_ops: 0,
            }],
            item_usage: vec![],
            price: Some(price()),
            reserved_per_cu_hour: Some(0.12),
            storage_per_gb_month: Some(0.03),
            active_hours_per_day: Some(8.0),
        };
        let report = analyze_capacity_metrics(&input);
        assert_eq!(report.right_sizing.action, RightSizingAction::ScaleDown);
        assert!(report.right_sizing.recommended_sku < CapacitySku::F16);
        assert_eq!(
            report.right_sizing.recommended_purchase_model,
            Some(PurchaseModel::PayAsYouGo)
        );
        assert!(report.right_sizing.estimated_monthly_savings.unwrap() > 0.0);
    }
}
