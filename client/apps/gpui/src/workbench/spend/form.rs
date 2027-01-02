//! The rules form as text, and back.

use sqlly_services::spend::settings::{DEFAULT_ALERTS, currency_code};
use sqlly_services::spend::{Budget, Decimal, Price, SpendRules, Unit};

/// What the form's text fields hold.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Typed {
    pub price: String,
    pub currency: String,
    pub region: String,
    pub query_cap: String,
    pub day_cap: String,
    pub budget: String,
    pub alerts: String,
    pub sample: String,
}

impl Typed {
    pub fn of(rules: &SpendRules) -> Self {
        let amount = |d: Option<Decimal>| d.map(|d| d.to_string()).unwrap_or_default();
        let price = rules.price.as_ref();
        let budget = rules.budget.as_ref();
        let alerts = budget.map_or(DEFAULT_ALERTS.to_vec(), |b| b.alert_at.clone());
        Self {
            price: amount(price.map(|p| p.amount)),
            currency: price.map(|p| p.currency.clone()).unwrap_or_default(),
            region: price.and_then(|p| p.region.clone()).unwrap_or_default(),
            query_cap: amount(rules.query_cap),
            day_cap: amount(rules.day_cap),
            budget: amount(budget.map(|b| b.month)),
            alerts: alerts
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", "),
            sample: rules.sample_percent.to_string(),
        }
    }

    /// The rules as typed, or the message for the first field that is wrong.
    /// An untouched price keeps the origin it had.
    pub fn rules(
        &self,
        base: &SpendRules,
        unit: Unit,
        on: chrono::NaiveDate,
    ) -> Result<SpendRules, &'static str> {
        let amount = |text: &str| match text.trim() {
            "" => Ok(None),
            text => Decimal::parse(text)
                .filter(|d| !d.is_zero())
                .map(Some)
                .ok_or("workbench.spend.form.bad_amount"),
        };
        let price = match amount(&self.price)? {
            None => None,
            Some(price) => {
                let currency =
                    currency_code(&self.currency).ok_or("workbench.spend.form.bad_currency")?;
                let region = Some(self.region.trim().to_string()).filter(|r| !r.is_empty());
                let same = base
                    .price
                    .as_ref()
                    .filter(|p| p.amount == price && p.currency == currency && p.region == region);
                Some(
                    same.cloned()
                        .unwrap_or_else(|| Price::entered(unit, price, currency, region, on)),
                )
            }
        };
        let (query_cap, day_cap) = (amount(&self.query_cap)?, amount(&self.day_cap)?);
        let budget = match amount(&self.budget)? {
            None => None,
            Some(month) => {
                let alert_at = self
                    .alerts
                    .split([',', ' '])
                    .filter(|part| !part.is_empty())
                    .map(|part| part.trim_end_matches('%').parse::<u64>())
                    .collect::<Result<Vec<_>, _>>()
                    .ok()
                    .filter(|levels| !levels.is_empty() && !levels.contains(&0))
                    .ok_or("workbench.spend.form.bad_alerts")?;
                Some(Budget { month, alert_at })
            }
        };
        let limited = query_cap.is_some() || day_cap.is_some() || budget.is_some();
        if limited && price.is_none() && !base.pays_for_slots {
            return Err("workbench.spend.form.price_needed");
        }
        let sample_percent = self
            .sample
            .trim()
            .trim_end_matches('%')
            .parse::<u32>()
            .ok()
            .filter(|n| (1..=100).contains(n))
            .ok_or("workbench.spend.form.bad_sample")?;
        Ok(SpendRules {
            price,
            query_cap,
            day_cap,
            budget,
            sample_percent,
            ..base.clone()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_services::spend::PriceOrigin;

    fn day() -> chrono::NaiveDate {
        chrono::NaiveDate::from_ymd_opt(2026, 12, 27).unwrap()
    }

    #[test]
    fn a_form_left_alone_keeps_the_origin_of_its_price() {
        let base = SpendRules {
            price: Price::bigquery_list("US"),
            query_cap: Decimal::parse("0.5"),
            ..Default::default()
        };
        let mut typed = Typed::of(&base);
        assert_eq!(typed.rules(&base, Unit::Tib, day()), Ok(base.clone()));
        typed.price = "5".into();
        let changed = typed.rules(&base, Unit::Tib, day()).unwrap();
        assert!(matches!(
            changed.price.unwrap().origin,
            PriceOrigin::Entered { .. }
        ));
    }

    #[test]
    fn a_cap_without_a_price_is_refused_rather_than_ignored() {
        let base = SpendRules::default();
        let typed = Typed {
            query_cap: "1".into(),
            ..Typed::of(&base)
        };
        assert_eq!(
            typed.rules(&base, Unit::Credit, day()),
            Err("workbench.spend.form.price_needed")
        );
        let typed = Typed {
            price: "2".into(),
            currency: "$".into(),
            ..Typed::of(&base)
        };
        assert_eq!(
            typed.rules(&base, Unit::Credit, day()),
            Err("workbench.spend.form.bad_currency")
        );
    }
}
