//! Measured external cost: usage SQLLY actually observed (provider calls and,
//! when the provider reports them, tokens) priced with rates the user
//! configured for that provider. Nothing here estimates usage or guesses a
//! price; an unknown usage record, a missing rate or a missing token count
//! makes the metric N/A with a reason.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::error::{Result, RetrievalError};
use crate::metric::MetricValue;

pub const EXTERNAL_COST_TOTAL: &str = "external_cost_total";
pub const EXTERNAL_CALL_COUNT: &str = "external_call_count";

/// One provider/model's observed usage during a search run (for example the
/// query embedding of a text-to-vector search).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalUsage {
    pub provider: String,
    pub model: String,
    pub calls: u64,
    /// Tokens the provider reported; `None` when it reports none.
    pub input_tokens: Option<u64>,
}

impl ExternalUsage {
    pub fn calls(provider: impl Into<String>, model: impl Into<String>, calls: u64) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
            calls,
            input_tokens: None,
        }
    }

    pub(crate) fn validate(&self) -> Result<()> {
        if self.provider.trim().is_empty() || self.model.trim().is_empty() {
            return Err(RetrievalError::InvalidDomain(
                "external usage requires a provider and model".into(),
            ));
        }
        Ok(())
    }
}

/// A user-configured price for one provider/model. Either component may be
/// absent; a token price with no reported token count cannot be applied.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderCostRate {
    pub provider: String,
    pub model: String,
    /// ISO 4217 code or any label the user chose; costs in different
    /// currencies are never summed.
    pub currency: String,
    pub per_call: Option<f64>,
    pub per_million_input_tokens: Option<f64>,
}

impl ProviderCostRate {
    pub fn validate(&self) -> Result<()> {
        if self.provider.trim().is_empty()
            || self.model.trim().is_empty()
            || self.currency.trim().is_empty()
        {
            return Err(RetrievalError::InvalidDomain(
                "cost rate requires provider, model, and currency".into(),
            ));
        }
        if self.per_call.is_none() && self.per_million_input_tokens.is_none() {
            return Err(RetrievalError::InvalidDomain(
                "cost rate declares neither a per-call nor a per-token price".into(),
            ));
        }
        for price in [self.per_call, self.per_million_input_tokens]
            .into_iter()
            .flatten()
        {
            if !price.is_finite() || price < 0.0 {
                return Err(RetrievalError::InvalidDomain(
                    "cost rates must be finite and non-negative".into(),
                ));
            }
        }
        Ok(())
    }
}

/// The configured rates, keyed by `(provider, model)`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CostRates {
    pub rates: Vec<ProviderCostRate>,
}

impl CostRates {
    pub fn is_empty(&self) -> bool {
        self.rates.is_empty()
    }

    pub fn validate(&self) -> Result<()> {
        self.validated_index().map(|_| ())
    }

    fn validated_index(&self) -> Result<HashMap<(&str, &str), &ProviderCostRate>> {
        let mut index = HashMap::with_capacity(self.rates.len());
        for rate in &self.rates {
            rate.validate()?;
            if index
                .insert((rate.provider.as_str(), rate.model.as_str()), rate)
                .is_some()
            {
                return Err(RetrievalError::InvalidDomain(format!(
                    "duplicate cost rate for {} / {}",
                    rate.provider, rate.model
                )));
            }
        }
        Ok(index)
    }
}

/// Total measured external cost and call count across runs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalCostSummary {
    pub currency: Option<String>,
    pub total: MetricValue<f64>,
    pub calls: MetricValue<f64>,
}

/// Price the usage of every run. `usages` yields one entry per run: `None`
/// when that run did not record usage (fixture or legacy runs), `Some(&[])`
/// when it made no external calls.
pub fn measured_external_cost<'a>(
    usages: impl IntoIterator<Item = Option<&'a [ExternalUsage]>>,
    rates: &CostRates,
) -> Result<ExternalCostSummary> {
    let rate_index = rates.validated_index()?;
    let mut total = 0.0_f64;
    let mut calls = 0_u64;
    let mut currency: Option<&str> = None;
    let mut unavailable: Option<String> = None;
    let mut calls_known = true;
    let mut runs = 0_usize;
    for usage in usages {
        runs += 1;
        let Some(usage) = usage else {
            calls_known = false;
            unavailable.get_or_insert_with(|| {
                "a run did not record external usage, so its cost is unknown".into()
            });
            continue;
        };
        for entry in usage {
            entry.validate()?;
            calls = calls.saturating_add(entry.calls);
            if entry.calls == 0 && entry.input_tokens.unwrap_or(0) == 0 {
                continue;
            }
            let Some(rate) = rate_index.get(&(entry.provider.as_str(), entry.model.as_str()))
            else {
                unavailable.get_or_insert_with(|| {
                    format!(
                        "no cost rate is configured for {} / {}",
                        entry.provider, entry.model
                    )
                });
                continue;
            };
            match currency {
                Some(existing) if existing != rate.currency => {
                    currency = None;
                    unavailable.get_or_insert_with(|| {
                        "configured rates use different currencies; costs are not converted".into()
                    });
                    continue;
                }
                _ => currency = Some(&rate.currency),
            }
            if let Some(per_call) = rate.per_call {
                total += per_call * entry.calls as f64;
            }
            if let Some(per_million) = rate.per_million_input_tokens {
                match entry.input_tokens {
                    Some(tokens) => total += per_million * tokens as f64 / 1_000_000.0,
                    None => {
                        unavailable.get_or_insert_with(|| {
                            format!(
                                "{} / {} has a per-token rate but reported no token counts",
                                entry.provider, entry.model
                            )
                        });
                    }
                }
            }
        }
    }
    if runs == 0 {
        unavailable.get_or_insert_with(|| "no runs were evaluated".into());
    }
    if !total.is_finite() {
        return Err(RetrievalError::InvalidDomain(
            "external cost computation is non-finite".into(),
        ));
    }
    let calls = if runs == 0 {
        MetricValue::not_applicable("no runs were evaluated")
    } else if calls_known {
        MetricValue::available(calls as f64)
    } else {
        MetricValue::not_applicable("a run did not record external usage")
    };
    Ok(ExternalCostSummary {
        currency: if unavailable.is_some() {
            None
        } else {
            currency.map(str::to_owned)
        },
        total: match unavailable {
            Some(reason) => MetricValue::not_applicable(reason),
            None => MetricValue::available(total),
        },
        calls,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metric::MetricStatus;

    fn rate(per_call: Option<f64>, per_million: Option<f64>) -> CostRates {
        CostRates {
            rates: vec![ProviderCostRate {
                provider: "remote".into(),
                model: "embed-1".into(),
                currency: "USD".into(),
                per_call,
                per_million_input_tokens: per_million,
            }],
        }
    }

    #[test]
    fn prices_observed_calls_and_reported_tokens() {
        let usage = [ExternalUsage {
            input_tokens: Some(2_000),
            ..ExternalUsage::calls("remote", "embed-1", 4)
        }];
        let summary = measured_external_cost(
            [Some(&usage[..]), Some(&[][..])],
            &rate(Some(0.5), Some(10.0)),
        )
        .unwrap();
        assert_eq!(summary.total.value, Some(4.0 * 0.5 + 10.0 * 2_000.0 / 1e6));
        assert_eq!(summary.calls.value, Some(4.0));
        assert_eq!(summary.currency.as_deref(), Some("USD"));
    }

    #[test]
    fn runs_without_external_calls_cost_zero_even_without_rates() {
        let summary = measured_external_cost([Some(&[][..])], &CostRates::default()).unwrap();
        assert_eq!(summary.total.value, Some(0.0));
        assert_eq!(summary.total.status, MetricStatus::Available);
    }

    #[test]
    fn unknown_usage_missing_rates_and_missing_tokens_are_na() {
        let unknown = measured_external_cost([None], &rate(Some(1.0), None)).unwrap();
        assert!(unknown.total.is_not_applicable());
        assert!(unknown.calls.is_not_applicable());

        let usage = [ExternalUsage::calls("other", "embed-2", 1)];
        let no_rate = measured_external_cost([Some(&usage[..])], &rate(Some(1.0), None)).unwrap();
        assert!(no_rate.total.reason.unwrap().contains("no cost rate"));

        let usage = [ExternalUsage::calls("remote", "embed-1", 1)];
        let no_tokens = measured_external_cost([Some(&usage[..])], &rate(None, Some(5.0))).unwrap();
        assert!(no_tokens.total.reason.unwrap().contains("token counts"));
    }

    #[test]
    fn invalid_rates_are_rejected() {
        assert!(measured_external_cost([None], &rate(Some(-1.0), None)).is_err());
        assert!(measured_external_cost([None], &rate(None, None)).is_err());
    }

    #[test]
    fn zero_runs_and_currency_mismatch_report_accurate_reasons_and_clear_currency() {
        let empty = measured_external_cost(
            std::iter::empty::<Option<&[ExternalUsage]>>(),
            &CostRates::default(),
        )
        .unwrap();
        assert!(empty.total.is_not_applicable());
        assert!(empty.calls.is_not_applicable());
        assert_eq!(
            empty.calls.reason.as_deref(),
            Some("no runs were evaluated")
        );
        assert_eq!(empty.currency, None);

        let mixed_rates = CostRates {
            rates: vec![
                ProviderCostRate {
                    provider: "p1".into(),
                    model: "m1".into(),
                    currency: "USD".into(),
                    per_call: Some(1.0),
                    per_million_input_tokens: None,
                },
                ProviderCostRate {
                    provider: "p2".into(),
                    model: "m2".into(),
                    currency: "EUR".into(),
                    per_call: Some(1.0),
                    per_million_input_tokens: None,
                },
            ],
        };
        let u1 = [ExternalUsage::calls("p1", "m1", 1)];
        let u2 = [ExternalUsage::calls("p2", "m2", 1)];
        let mismatch =
            measured_external_cost([Some(&u1[..]), Some(&u2[..])], &mixed_rates).unwrap();
        assert!(mismatch.total.is_not_applicable());
        assert_eq!(mismatch.currency, None);
    }
}
