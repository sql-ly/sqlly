//! OneLake storage tiers: what a workspace's lifecycle settings say, and
//! what moving data between tiers costs.
//!
//! - <https://learn.microsoft.com/en-us/fabric/onelake/onelake-storage-tiers>
//! - <https://learn.microsoft.com/en-us/fabric/onelake/onelake-consumption>
//! - <https://learn.microsoft.com/en-us/rest/api/fabric/core/onelake-settings/get-settings>
//! - <https://learn.microsoft.com/en-us/rest/api/fabric/core/onelake-lifecycle-policy/export-policy>

use serde::Serialize;
use serde_json::Value;

use crate::capacity::price::CuPrice;
use crate::rest::{
    ApiError, FabricClient, FabricTransport, Method, Sleeper, classify, encode_path_segment,
    json_str, non_empty,
};

pub const DOCS_TIERS: &str =
    "https://learn.microsoft.com/en-us/fabric/onelake/onelake-storage-tiers";

/// One transaction covers up to this much of a file.
pub const TRANSACTION_BYTES: u64 = 4 * 1024 * 1024;
const GB: f64 = 1024.0 * 1024.0 * 1024.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub enum Tier {
    Hot,
    Cool,
    Cold,
}

impl Tier {
    pub const ALL: [Self; 3] = [Self::Hot, Self::Cool, Self::Cold];

    pub fn from_api(s: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|t| t.api_name().eq_ignore_ascii_case(s))
    }

    pub fn api_name(self) -> &'static str {
        match self {
            Self::Hot => "Hot",
            Self::Cool => "Cool",
            Self::Cold => "Cold",
        }
    }

    /// Capacity unit seconds for 10,000 read transactions.
    pub fn read_rate(self) -> f64 {
        match self {
            Self::Hot => 104.0,
            Self::Cool => 260.0,
            Self::Cold => 2_600.0,
        }
    }

    /// Capacity unit seconds for 10,000 write transactions.
    pub fn write_rate(self) -> f64 {
        match self {
            Self::Hot => 1_626.0,
            Self::Cool => 2_600.0,
            Self::Cold => 5_200.0,
        }
    }

    /// Capacity unit seconds for each GB read back.
    pub fn retrieval_rate(self) -> f64 {
        match self {
            Self::Hot => 0.0,
            Self::Cool => 200.0,
            Self::Cold => 600.0,
        }
    }

    /// Days a file is billed for in this tier even when it leaves earlier.
    pub fn minimum_days(self) -> u32 {
        match self {
            Self::Hot => 0,
            Self::Cool => 30,
            Self::Cold => 90,
        }
    }
}

/// Storage prices per GB and month.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StoragePrices {
    pub hot: f64,
    pub cool: f64,
    pub cold: f64,
    pub currency: String,
    /// The example prices printed in Microsoft's documentation, not this
    /// tenant's.
    pub is_documentation_example: bool,
}

impl Default for StoragePrices {
    fn default() -> Self {
        Self {
            hot: 0.023,
            cool: 0.0125,
            cold: 0.004,
            currency: "USD".into(),
            is_documentation_example: true,
        }
    }
}

impl StoragePrices {
    pub fn per_gb(&self, tier: Tier) -> f64 {
        match tier {
            Tier::Hot => self.hot,
            Tier::Cool => self.cool,
            Tier::Cold => self.cold,
        }
    }

    pub fn monthly(&self, tier: Tier, bytes: u64) -> f64 {
        bytes as f64 / GB * self.per_gb(tier)
    }
}

/// Files in one tier.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct TierUse {
    pub files: u64,
    pub bytes: u64,
    /// 4 MB blocks, at least one per file.
    pub blocks: u64,
}

impl TierUse {
    pub fn add(&mut self, bytes: u64) {
        self.files += 1;
        self.bytes += bytes;
        self.blocks += bytes.div_ceil(TRANSACTION_BYTES).max(1);
    }
}

/// What it costs once to move files, and what it changes each month.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct MoveCost {
    pub from: Tier,
    pub to: Tier,
    pub moved: TierUse,
    /// One transaction per file.
    pub transaction_cu_seconds_low: f64,
    /// One transaction per 4 MB block. The documentation gives the rate per
    /// transaction but not which of the two a move is counted by.
    pub transaction_cu_seconds_high: f64,
    /// Only when moving to a warmer tier.
    pub retrieval_cu_seconds: f64,
    /// Storage money saved each month; negative when it costs more.
    pub monthly_saving: f64,
    /// The most the early move out of `from` can add: its minimum stay, for
    /// files that arrived today.
    pub early_deletion_fee_max: f64,
}

pub fn move_cost(from: Tier, to: Tier, moved: TierUse, prices: &StoragePrices) -> MoveCost {
    let warmer = to < from;
    // Cooler: writes at the destination's rate. Warmer: reads at the
    // source's rate, plus getting the data back.
    let per_ten_thousand = if from == to {
        0.0
    } else if warmer {
        from.read_rate()
    } else {
        to.write_rate()
    };
    let rate = per_ten_thousand / 10_000.0;
    let retrieval = if warmer {
        moved.bytes as f64 / GB * from.retrieval_rate()
    } else {
        0.0
    };
    let fee = if from == to {
        0.0
    } else {
        prices.monthly(from, moved.bytes) * f64::from(from.minimum_days()) / 30.0
    };
    MoveCost {
        from,
        to,
        moved,
        transaction_cu_seconds_low: moved.files as f64 * rate,
        transaction_cu_seconds_high: moved.blocks as f64 * rate,
        retrieval_cu_seconds: retrieval,
        monthly_saving: prices.monthly(from, moved.bytes) - prices.monthly(to, moved.bytes),
        early_deletion_fee_max: fee,
    }
}

impl MoveCost {
    pub fn cu_seconds_high(&self) -> f64 {
        self.transaction_cu_seconds_high + self.retrieval_cu_seconds
    }

    pub fn cu_seconds_low(&self) -> f64 {
        self.transaction_cu_seconds_low + self.retrieval_cu_seconds
    }

    /// Months until the monthly saving has paid for the move at its highest
    /// estimate. `None` when it saves nothing, or the storage prices and the
    /// capacity price are in different currencies.
    pub fn months_to_pay_back(&self, cu: &CuPrice, prices: &StoragePrices) -> Option<f64> {
        let same = cu.currency.eq_ignore_ascii_case(&prices.currency);
        (same && self.monthly_saving > 0.0).then(|| {
            (cu.amount_for_cu_seconds(self.cu_seconds_high()) + self.early_deletion_fee_max)
                / self.monthly_saving
        })
    }
}

/// `GET /workspaces/{id}/onelake/settings`. A part the service left out is
/// `None`: it is not the same as off.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct OneLakeSettings {
    pub default_tier: Option<String>,
    /// `Active` or `Inactive`.
    pub policy: Option<String>,
    pub access_time_tracking: Option<String>,
    /// `Enabled` or `Disabled`.
    pub soft_delete: Option<String>,
    pub soft_delete_days: Option<u32>,
    /// `(scope, days)` of each immutability policy.
    pub immutability: Vec<(String, Option<u32>)>,
}

fn days(v: &Value, key: &str) -> Option<u32> {
    v.get(key)?.as_u64().and_then(|n| u32::try_from(n).ok())
}

pub fn parse_settings(body: &str) -> Result<OneLakeSettings, ApiError> {
    let v: Value = serde_json::from_str(body)
        .map_err(|e| ApiError::InvalidResponse(format!("OneLake settings are not JSON: {e}")))?;
    if !v.is_object() {
        return Err(ApiError::InvalidResponse(
            "OneLake settings are not an object".into(),
        ));
    }
    let lifecycle = v.get("lifecycle").cloned().unwrap_or_default();
    let soft = v.get("fileSoftDelete").cloned().unwrap_or_default();
    Ok(OneLakeSettings {
        default_tier: non_empty(json_str(&lifecycle, "defaultTier")),
        policy: non_empty(json_str(&lifecycle, "policy")),
        access_time_tracking: non_empty(json_str(&lifecycle, "accessTimeTracking")),
        soft_delete: non_empty(json_str(&soft, "status")),
        soft_delete_days: days(&soft, "retentionPeriodInDays"),
        immutability: v
            .get("immutabilityPolicies")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .map(|p| {
                        (
                            json_str(p, "scope").unwrap_or_default(),
                            days(p, "retentionDays"),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default(),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum RuleClock {
    LastAccess,
    Modified,
    Created,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LifecycleRule {
    pub name: String,
    pub enabled: bool,
    /// `(target tier, days, counted from)`.
    pub moves: Vec<(Tier, u32, RuleClock)>,
    pub back_to_hot_on_access: bool,
    /// Empty means the whole workspace.
    pub prefixes: Vec<String>,
}

pub fn parse_policy(body: &str) -> Result<Vec<LifecycleRule>, ApiError> {
    let v: Value = serde_json::from_str(body)
        .map_err(|e| ApiError::InvalidResponse(format!("lifecycle policy is not JSON: {e}")))?;
    let rules = v
        .pointer("/properties/policy/rules")
        .or_else(|| v.pointer("/policy/rules"))
        .and_then(Value::as_array)
        .ok_or_else(|| ApiError::InvalidResponse("lifecycle policy has no rules list".into()))?;
    Ok(rules
        .iter()
        .map(|r| {
            let base = r
                .pointer("/definition/actions/baseBlob")
                .cloned()
                .unwrap_or_default();
            let moves = [("tierToCool", Tier::Cool), ("tierToCold", Tier::Cold)]
                .into_iter()
                .filter_map(|(key, tier)| {
                    let action = base.get(key)?;
                    [
                        ("daysAfterLastAccessTimeGreaterThan", RuleClock::LastAccess),
                        ("daysAfterModificationGreaterThan", RuleClock::Modified),
                        ("daysAfterCreationGreaterThan", RuleClock::Created),
                    ]
                    .into_iter()
                    .find_map(|(key, clock)| Some((tier, days(action, key)?, clock)))
                })
                .collect();
            LifecycleRule {
                name: json_str(r, "name").unwrap_or_default(),
                enabled: r.get("enabled").and_then(Value::as_bool).unwrap_or(true),
                moves,
                back_to_hot_on_access: base
                    .get("enableAutoTierToHotFromCool")
                    .is_some_and(|v| v.as_bool() != Some(false) && !v.is_null()),
                prefixes: r
                    .pointer("/definition/filters/prefixMatch")
                    .and_then(Value::as_array)
                    .map(|l| {
                        l.iter()
                            .filter_map(|p| p.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default(),
            }
        })
        .collect())
}

/// Fabric documents `PolicyNotFound` as the error code, but answers with
/// `EntityNotFound` and names the real code under `moreDetails`.
fn says_no_policy(body: &str) -> bool {
    let is_code = |v: &Value| json_str(v, "errorCode").is_some_and(|c| c == "PolicyNotFound");
    serde_json::from_str::<Value>(body).is_ok_and(|v| {
        is_code(&v)
            || v.get("moreDetails")
                .and_then(Value::as_array)
                .is_some_and(|details| details.iter().any(is_code))
    })
}

impl<T: FabricTransport + ?Sized, S: Sleeper + ?Sized> FabricClient<'_, T, S> {
    /// Needs the workspace admin role.
    pub async fn onelake_settings(&self, workspace_id: &str) -> Result<OneLakeSettings, ApiError> {
        let url = format!(
            "{}/workspaces/{}/onelake/settings",
            self.base(),
            encode_path_segment(workspace_id)
        );
        let reply = self.retry_throttled(|| self.get_ok(&url)).await?;
        parse_settings(&reply.body)
    }

    /// The workspace's lifecycle rules; empty when it has no policy. A POST
    /// that only reads. Needs the workspace admin role.
    pub async fn lifecycle_rules(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<LifecycleRule>, ApiError> {
        let url = format!(
            "{}/workspaces/{}/onelake/lifecycle/exportPolicy",
            self.base(),
            encode_path_segment(workspace_id)
        );
        let reply = self
            .retry_throttled(|| async {
                let reply = self.send_with(Method::Post, &url, None).await?;
                if says_no_policy(&reply.body) {
                    return Ok(None);
                }
                classify(&reply)?;
                Ok(Some(reply.body))
            })
            .await?;
        reply.map_or(Ok(Vec::new()), |body| parse_policy(&body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capacity::price::PriceSource;
    use crate::test_support::{FakeTransport, NoSleep, reply, run};

    fn uses(files: u64, each: u64) -> TierUse {
        let mut u = TierUse::default();
        for _ in 0..files {
            u.add(each);
        }
        u
    }

    #[test]
    fn a_small_file_is_one_transaction_and_a_large_one_several() {
        assert_eq!(uses(1, 0).blocks, 1);
        assert_eq!(uses(1, TRANSACTION_BYTES).blocks, 1);
        assert_eq!(uses(1, TRANSACTION_BYTES + 1).blocks, 2);
        assert_eq!(uses(10_000, 100).blocks, 10_000);
    }

    #[test]
    fn a_cooler_move_writes_at_the_destination_rate() {
        let prices = StoragePrices::default();
        let c = move_cost(Tier::Hot, Tier::Cold, uses(10_000, 100), &prices);
        assert!((c.transaction_cu_seconds_low - 5_200.0).abs() < 1e-6);
        assert_eq!(c.retrieval_cu_seconds, 0.0);
        assert_eq!(c.early_deletion_fee_max, 0.0, "hot has no minimum stay");
        assert!(c.monthly_saving > 0.0);
    }

    #[test]
    fn a_warmer_move_reads_at_the_source_rate_and_pays_to_get_data_back() {
        let prices = StoragePrices::default();
        let one_gb = uses(1, 1024 * 1024 * 1024);
        let c = move_cost(Tier::Cold, Tier::Hot, one_gb, &prices);
        assert!((c.transaction_cu_seconds_low - 0.26).abs() < 1e-9);
        assert!((c.transaction_cu_seconds_high - 256.0 * 0.26).abs() < 1e-9);
        assert!((c.retrieval_cu_seconds - 600.0).abs() < 1e-9);
        assert!((c.early_deletion_fee_max - 0.004 * 3.0).abs() < 1e-9);
        assert!(c.monthly_saving < 0.0);
        let same = move_cost(Tier::Cool, Tier::Cool, one_gb, &prices);
        assert_eq!(same.cu_seconds_high(), 0.0);
        assert_eq!(same.early_deletion_fee_max, 0.0);
    }

    #[test]
    fn payback_is_not_given_when_nothing_is_saved_or_currencies_differ() {
        let prices = StoragePrices::default();
        let cu = |currency: &str| CuPrice {
            per_cu_hour: 0.18,
            currency: currency.into(),
            region: "eastus".into(),
            source: PriceSource::Entered,
        };
        let cooler = move_cost(Tier::Hot, Tier::Cool, uses(10, 1 << 30), &prices);
        assert!(cooler.months_to_pay_back(&cu("USD"), &prices).unwrap() > 0.0);
        assert_eq!(cooler.months_to_pay_back(&cu("EUR"), &prices), None);
        let warmer = move_cost(Tier::Cool, Tier::Hot, uses(10, 1 << 30), &prices);
        assert_eq!(warmer.months_to_pay_back(&cu("USD"), &prices), None);
    }

    #[test]
    fn a_setting_the_service_left_out_is_not_read_as_off() {
        assert_eq!(parse_settings("{}").unwrap(), OneLakeSettings::default());
        let s = parse_settings(
            r#"{"lifecycle":{"defaultTier":"Cool","policy":"Active"},"fileSoftDelete":{"status":"Enabled","retentionPeriodInDays":14},"immutabilityPolicies":[{"scope":"DiagnosticLogs","retentionDays":30}]}"#,
        )
        .unwrap();
        assert_eq!(s.default_tier.as_deref(), Some("Cool"));
        assert_eq!(s.soft_delete_days, Some(14));
        assert_eq!(s.immutability, vec![("DiagnosticLogs".into(), Some(30))]);
        assert!(parse_settings("[]").is_err());
    }

    const POLICY: &str = r#"{"properties":{"policy":{"rules":[{"name":"old","type":"Lifecycle","definition":{"actions":{"baseBlob":{"tierToCool":{"daysAfterLastAccessTimeGreaterThan":30},"tierToCold":{"daysAfterModificationGreaterThan":90},"enableAutoTierToHotFromCool":true}},"filters":{"blobTypes":["blockBlob"],"prefixMatch":["ws/item/Files"]}}}]}}}"#;

    #[test]
    fn the_policy_is_read_with_its_clocks() {
        let rules = parse_policy(POLICY).unwrap();
        assert!(rules[0].enabled, "on unless it says otherwise");
        assert_eq!(
            rules[0].moves,
            vec![
                (Tier::Cool, 30, RuleClock::LastAccess),
                (Tier::Cold, 90, RuleClock::Modified)
            ]
        );
        assert!(rules[0].back_to_hot_on_access);
        assert_eq!(rules[0].prefixes, vec!["ws/item/Files"]);
    }

    #[test]
    fn no_policy_is_an_empty_list_and_no_permission_is_an_error() {
        let get = |status: u16, body: &str| {
            let t = FakeTransport::new(vec![reply(status, body)]);
            let client = FabricClient::new(&t, &NoSleep, "tok");
            run(client.lifecycle_rules("ws"))
        };
        assert_eq!(get(404, r#"{"errorCode":"PolicyNotFound"}"#), Ok(vec![]));
        // What Fabric really sends.
        let nested = r#"{"errorCode":"EntityNotFound","moreDetails":[{"errorCode":"PolicyNotFound","message":"No lifecycle policy found"}]}"#;
        assert_eq!(get(404, nested), Ok(vec![]));
        // A workspace that does not exist is still an error.
        let no_workspace = r#"{"errorCode":"EntityNotFound"}"#;
        assert!(matches!(
            get(404, no_workspace),
            Err(ApiError::NotFound { .. })
        ));
        assert!(matches!(get(403, "{}"), Err(ApiError::Forbidden { .. })));
        assert_eq!(get(200, POLICY).unwrap().len(), 1);
    }
}
