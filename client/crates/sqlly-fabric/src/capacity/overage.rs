//! Limits on spending: capacity overage and workspace CU caps.

use serde::Serialize;
use serde_json::Value;

use super::facts;
use super::price::CuPrice;
use crate::rest::{
    ApiError, FabricClient, FabricTransport, Sleeper, encode_path_segment, json_str,
};

/// Whether a capacity pays for usage above its size instead of throttling.
/// <https://learn.microsoft.com/en-us/rest/api/fabric/core/capacities/get-overage-configuration>
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct OverageConfig {
    pub enabled: bool,
    /// CU hours allowed in any 24 hours. Usage can pass it slightly: Fabric
    /// checks every five minutes.
    pub threshold_cu_hours: Option<f64>,
}

impl OverageConfig {
    /// The most a day of overage costs at the threshold, on top of the
    /// capacity. `listed` is Azure's overage rate; without it the
    /// documented three times the pay-as-you-go price is used.
    pub fn daily_exposure(&self, price: &CuPrice, listed: Option<f64>) -> Option<f64> {
        if !self.enabled {
            return Some(0.0);
        }
        let rate = listed.unwrap_or(price.per_cu_hour * facts::OVERAGE_MULTIPLIER.value);
        self.threshold_cu_hours.map(|h| h * rate)
    }
}

pub fn parse_overage(body: &str) -> Result<OverageConfig, ApiError> {
    let v: Value =
        serde_json::from_str(body).map_err(|e| ApiError::InvalidResponse(e.to_string()))?;
    let state = json_str(&v, "state")
        .ok_or_else(|| ApiError::InvalidResponse("overage without a state".into()))?;
    Ok(OverageConfig {
        enabled: state.eq_ignore_ascii_case("Enabled"),
        threshold_cu_hours: v.get("thresholdCapacityUnitHours").and_then(Value::as_f64),
    })
}

impl<T: FabricTransport + ?Sized, S: Sleeper + ?Sized> FabricClient<'_, T, S> {
    /// Reads a capacity's overage setting. Only its admins may.
    pub async fn get_overage_config(&self, capacity_id: &str) -> Result<OverageConfig, ApiError> {
        let url = format!(
            "{}/capacities/{}/overageConfiguration",
            self.base(),
            encode_path_segment(capacity_id)
        );
        let reply = self.retry_throttled(|| self.get_ok(&url)).await?;
        parse_overage(&reply.body)
    }
}

/// A workspace's use against its surge protection limit. Fabric has no API
/// that returns the limit, so the user types it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WorkspaceCap {
    pub limit_cu_hours: f64,
    pub used_cu_hours: f64,
    pub used_pct: f64,
}

/// `limit_pct` is the share of the capacity's day the admin allows one
/// workspace in any 24 hours. `None` for a limit that is not a percentage,
/// and for F0, which has no surge protection.
pub fn workspace_cap(units: u32, limit_pct: f64, used_cu_hours: f64) -> Option<WorkspaceCap> {
    if units == 0 || !(limit_pct > 0.0 && limit_pct <= 100.0) {
        return None;
    }
    let limit_cu_hours = f64::from(units) * 24.0 * limit_pct / 100.0;
    Some(WorkspaceCap {
        limit_cu_hours,
        used_cu_hours,
        used_pct: used_cu_hours / limit_cu_hours * 100.0,
    })
}

#[cfg(test)]
mod tests {
    use super::super::cost::tests::price;
    use super::*;
    use crate::test_support::{FakeSleeper, FakeTransport, reply, run};

    #[test]
    fn reads_the_documented_reply() {
        let t = FakeTransport::new(vec![reply(
            200,
            r#"{"state":"Enabled","thresholdCapacityUnitHours":1000}"#,
        )]);
        let s = FakeSleeper::default();
        let c = run(FabricClient::new(&t, &s, "tok").get_overage_config("a/b")).unwrap();
        assert_eq!(c.threshold_cu_hours, Some(1000.0));
        assert!(t.urls()[0].ends_with("/v1/capacities/a%2Fb/overageConfiguration"));
        assert!((c.daily_exposure(&price(0.18), None).unwrap() - 540.0).abs() < 1e-9);
        assert_eq!(c.daily_exposure(&price(0.18), Some(0.5)), Some(500.0));
        let off = parse_overage(r#"{"state":"Disabled"}"#).unwrap();
        assert_eq!(off.daily_exposure(&price(0.18), None), Some(0.0));
        assert!(parse_overage("{}").is_err());
    }

    #[test]
    fn a_cap_is_a_share_of_the_capacitys_day() {
        // Microsoft's example: 5% of an F2 is 2.4 CU hours.
        let c = workspace_cap(2, 5.0, 1.2).unwrap();
        assert!((c.limit_cu_hours - 2.4).abs() < 1e-9);
        assert!((c.used_pct - 50.0).abs() < 1e-9);
        assert_eq!(workspace_cap(0, 5.0, 1.0), None);
        assert_eq!(workspace_cap(2, 0.0, 1.0), None);
        assert_eq!(workspace_cap(2, f64::NAN, 1.0), None);
    }
}
