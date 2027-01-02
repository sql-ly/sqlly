//! The check before a run: what it is expected to cost, and whether that is
//! over a cap.

use std::path::Path;

use chrono::{DateTime, Utc};
use sqlly_core::{ConnectionProfile, StudioError, WarehouseSettings};

use super::decimal::{Decimal, Money};
use super::runs::{self, DayTotal, PastCosts};
use super::settings::{NoEstimate, OverCap, SpendRules, Unit};
use super::{Warehouse, fingerprint_of};

/// BigQuery bills at least this for a query, and for each table it reads.
const BIGQUERY_MINIMUM: u64 = 10 * MIB;
const MIB: u64 = 1024 * 1024;

/// Why there is no figure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unknown {
    /// The question to the service failed.
    CheckFailed(String),
    /// The service refuses this text; running it fails the same way.
    Rejected(String),
    /// This text was not in the last ledger read.
    NoHistory { read_at: DateTime<Utc>, days: u32 },
    /// The ledger was never read on this computer.
    LedgerNeverRead,
    /// BigQuery said 0 bytes for a query that reads tables. It says that for
    /// free metadata reads and for tables with row-level security alike.
    ZeroReported,
    /// The service gave no figure for this text.
    NoFigure,
    /// A script or a model is billed by rules a dry run does not cover.
    NotCovered(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Estimate {
    /// BigQuery dry run: billed at most this, or at least this when
    /// `at_least`.
    Bytes {
        bytes: u64,
        money: Option<Money>,
        at_least: bool,
    },
    /// Slots are paid for, so the run has no price of its own.
    Slots {
        bytes: Option<u64>,
    },
    /// What earlier runs of the same text cost. Not a prediction.
    Past {
        runs: u64,
        unit: Unit,
        low: Decimal,
        high: Decimal,
        money: Option<(Money, Money)>,
        last: Option<DateTime<Utc>>,
        read_at: DateTime<Utc>,
    },
    None(Unknown),
}

impl Estimate {
    /// The amount a cap is compared with.
    fn expected(&self) -> Option<&Money> {
        match self {
            Self::Bytes { money, .. } => money.as_ref(),
            Self::Past { money, .. } => money.as_ref().map(|(_, high)| high),
            Self::Slots { .. } | Self::None(_) => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reason {
    OverQueryCap {
        cap: Money,
    },
    /// What was spent today, with this run on top, passes the cap.
    OverDayCap {
        cap: Money,
    },
    /// A cap is set and this run could not be compared with it.
    NotChecked,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    Ask(Vec<Reason>),
    Block(Vec<Reason>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checked {
    pub estimate: Estimate,
    pub today: DayTotal,
    pub verdict: Verdict,
}

/// Compare an estimate and the day so far with the caps.
pub fn judge(rules: &SpendRules, estimate: &Estimate, today: &DayTotal) -> Verdict {
    if matches!(estimate, Estimate::None(Unknown::Rejected(_))) {
        return Verdict::Allow;
    }
    let capped = rules.query_cap.is_some() || rules.day_cap.is_some();
    let ask = rules.no_estimate == NoEstimate::Ask;
    let mut over = Vec::new();
    let mut unchecked = false;
    if let Some(price) = &rules.price {
        let money = |amount: Decimal| Money {
            amount,
            currency: price.currency.clone(),
        };
        let expected = estimate.expected().map(|m| m.amount);
        if let Some(cap) = rules.query_cap
            && expected.is_some_and(|amount| amount > cap)
        {
            over.push(Reason::OverQueryCap { cap: money(cap) });
        }
        if let Some(cap) = rules.day_cap {
            let spent = today.spent.as_ref().map_or(Decimal::ZERO, |m| m.amount);
            let total = spent.plus(expected.unwrap_or(Decimal::ZERO));
            if spent >= cap || total.is_none_or(|total| total > cap) {
                over.push(Reason::OverDayCap { cap: money(cap) });
            }
        }
    } else if capped && !rules.pays_for_slots {
        unchecked = true;
    }
    unchecked |= match estimate {
        // The service was asked and could not say: a cap was not checked.
        Estimate::None(
            Unknown::CheckFailed(_)
            | Unknown::ZeroReported
            | Unknown::NoFigure
            | Unknown::NotCovered(_),
        ) => capped || ask,
        Estimate::None(_) => ask,
        // An amount the price does not cover.
        Estimate::Bytes { money: None, .. } | Estimate::Past { money: None, .. } => capped,
        // At least this much, and no more is known.
        Estimate::Bytes { at_least: true, .. } => over.is_empty() && (capped || ask),
        _ => false,
    };
    if !over.is_empty() && rules.over_cap == OverCap::Block {
        return Verdict::Block(over);
    }
    if unchecked {
        over.push(Reason::NotChecked);
    }
    if over.is_empty() {
        Verdict::Allow
    } else {
        Verdict::Ask(over)
    }
}

/// Estimate `sql` and judge it. Free: BigQuery does not bill a dry run, and
/// the other two are answered from the last ledger read on this computer.
pub async fn check(
    profile: &ConnectionProfile,
    sql: &str,
    rules: &SpendRules,
    dir: &Path,
    now: DateTime<Utc>,
) -> Option<Checked> {
    let warehouse = Warehouse::of(profile.database_type)?;
    let past = PastCosts::load(dir, profile.id.0);
    let estimate = match warehouse {
        Warehouse::BigQuery => match dry_run(profile, sql).await {
            Ok(run) => outside_session(bigquery_estimate(&run, rules), profile),
            Err(error) => Estimate::None(Unknown::CheckFailed(error.to_string())),
        },
        Warehouse::Snowflake | Warehouse::Databricks => past_estimate(
            past.as_ref(),
            &fingerprint_of(profile, sql),
            rules,
            warehouse,
        ),
    };
    let log = runs::load(dir, profile.id.0).unwrap_or_default();
    let today = runs::day_total(&log, past.as_ref(), rules, now.date_naive());
    let verdict = judge(rules, &estimate, &today);
    Some(Checked {
        estimate,
        today,
        verdict,
    })
}

/// The dry run is sent outside the connection's session, so a temporary table
/// the run would find makes it fail. That refusal says nothing about the run.
fn outside_session(estimate: Estimate, profile: &ConnectionProfile) -> Estimate {
    match (estimate, &profile.warehouse) {
        (Estimate::None(Unknown::Rejected(why)), Some(WarehouseSettings::BigQuery(settings)))
            if settings.use_session =>
        {
            Estimate::None(Unknown::CheckFailed(why))
        }
        (estimate, _) => estimate,
    }
}

async fn dry_run(
    profile: &ConnectionProfile,
    sql: &str,
) -> Result<sqlly_engines::bigquery::job::DryRun, StudioError> {
    use sqlly_engines::bigquery;
    let ready = crate::cloud_auth::warehouse::signed_in(profile).await?;
    let client = bigquery::open_client(&ready.profile).await?;
    bigquery::dry_run(&client, sql).await
}

fn bigquery_estimate(run: &sqlly_engines::bigquery::job::DryRun, rules: &SpendRules) -> Estimate {
    use sqlly_engines::bigquery::job::Accuracy;
    if let Some(problem) = &run.error {
        return Estimate::None(Unknown::Rejected(problem.message.clone()));
    }
    if rules.pays_for_slots {
        return Estimate::Slots {
            bytes: run.bytes_processed,
        };
    }
    if let Some(kind) = run
        .statement_type
        .as_deref()
        .filter(|kind| matches!(*kind, "SCRIPT" | "CREATE_MODEL" | "CALL"))
    {
        return Estimate::None(Unknown::NotCovered(kind.to_string()));
    }
    let tables = run.referenced_tables.len() as u64;
    let bytes = match run.bytes_processed {
        None => return Estimate::None(Unknown::NoFigure),
        Some(0) if tables > 0 => return Estimate::None(Unknown::ZeroReported),
        Some(0) => 0,
        Some(bytes) => bytes
            .checked_next_multiple_of(MIB)
            .unwrap_or(bytes)
            .max(BIGQUERY_MINIMUM.saturating_mul(tables.max(1))),
    };
    Estimate::Bytes {
        bytes,
        money: rules.price.as_ref().and_then(|p| p.for_bytes(bytes)),
        at_least: run.accuracy == Accuracy::LowerBound,
    }
}

fn past_estimate(
    past: Option<&PastCosts>,
    print: &str,
    rules: &SpendRules,
    warehouse: Warehouse,
) -> Estimate {
    let Some(past) = past else {
        return Estimate::None(Unknown::LedgerNeverRead);
    };
    let Some(runs) = past.queries.get(print) else {
        return Estimate::None(Unknown::NoHistory {
            read_at: past.read_at,
            days: past.days,
        });
    };
    let unit = warehouse.unit();
    let price = rules.price.as_ref().filter(|p| p.per == unit);
    Estimate::Past {
        runs: runs.runs,
        unit,
        low: runs.low,
        high: runs.high,
        money: price.and_then(|p| Some((p.for_quantity(runs.low)?, p.for_quantity(runs.high)?))),
        last: runs.last,
        read_at: past.read_at,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spend::Price;
    use crate::spend::runs::PastRuns;
    use sqlly_engines::bigquery::job::{Accuracy, DryRun, ObjectRef};

    fn dry(bytes: Option<u64>, tables: usize) -> DryRun {
        let table = ObjectRef {
            project: "p".into(),
            dataset: "d".into(),
            name: "t".into(),
        };
        DryRun {
            bytes_processed: bytes,
            accuracy: Accuracy::UpperBound,
            statement_type: Some("SELECT".into()),
            referenced_tables: vec![table; tables],
            referenced_routines: Vec::new(),
            schema: Vec::new(),
            undeclared_parameters: Vec::new(),
            location: None,
            error: None,
        }
    }

    fn rules(query: Option<&str>, day: Option<&str>) -> SpendRules {
        SpendRules {
            price: Price::bigquery_list("US"),
            query_cap: query.and_then(Decimal::parse),
            day_cap: day.and_then(Decimal::parse),
            ..Default::default()
        }
    }

    fn usd(text: &str) -> Money {
        Money {
            amount: Decimal::parse(text).unwrap(),
            currency: "USD".into(),
        }
    }

    #[test]
    fn a_run_over_the_cap_is_asked_about_or_blocked() {
        let mut rules = rules(Some("5"), None);
        let day = DayTotal::default();
        let over = bigquery_estimate(&dry(Some(1 << 40), 1), &rules);
        assert!(matches!(judge(&rules, &over, &day), Verdict::Ask(_)));
        rules.over_cap = OverCap::Block;
        assert_eq!(
            judge(&rules, &over, &day),
            Verdict::Block(vec![Reason::OverQueryCap { cap: usd("5") }])
        );
        let under = bigquery_estimate(&dry(Some(1 << 30), 1), &rules);
        assert_eq!(judge(&rules, &under, &day), Verdict::Allow);
    }

    #[test]
    fn the_day_cap_counts_what_was_already_spent() {
        let rules = rules(None, Some("10"));
        let small = bigquery_estimate(&dry(Some(1 << 40), 1), &rules);
        let spent = |text: &str| DayTotal {
            runs: 1,
            spent: Some(usd(text)),
            unknown: 0,
        };
        assert_eq!(judge(&rules, &small, &spent("3")), Verdict::Allow);
        assert!(matches!(
            judge(&rules, &small, &spent("4")),
            Verdict::Ask(_)
        ));
        let none = Estimate::None(Unknown::LedgerNeverRead);
        assert!(matches!(
            judge(&rules, &none, &spent("10")),
            Verdict::Ask(_)
        ));
    }

    #[test]
    fn small_reads_cost_the_minimum_and_zero_is_not_free() {
        let rules = rules(None, None);
        assert!(matches!(
            bigquery_estimate(&dry(Some(5), 3), &rules),
            Estimate::Bytes { bytes, .. } if bytes == 30 * MIB
        ));
        assert_eq!(
            bigquery_estimate(&dry(Some(0), 1), &rules),
            Estimate::None(Unknown::ZeroReported)
        );
        assert_eq!(
            bigquery_estimate(&dry(None, 1), &rules),
            Estimate::None(Unknown::NoFigure)
        );
    }

    #[test]
    fn slots_never_get_a_price_per_byte() {
        let mut rules = rules(Some("0.01"), None);
        rules.pays_for_slots = true;
        let estimate = bigquery_estimate(&dry(Some(1 << 40), 1), &rules);
        assert!(matches!(estimate, Estimate::Slots { .. }));
        assert_eq!(
            judge(&rules, &estimate, &DayTotal::default()),
            Verdict::Allow
        );
    }

    #[test]
    fn a_cap_that_cannot_be_checked_is_never_passed_in_silence() {
        let mut no_price = rules(Some("5"), None);
        no_price.price = None;
        let estimate = bigquery_estimate(&dry(Some(1 << 40), 1), &no_price);
        let day = DayTotal::default();
        let asked = Verdict::Ask(vec![Reason::NotChecked]);
        assert_eq!(judge(&no_price, &estimate, &day), asked);
        let failed = Estimate::None(Unknown::CheckFailed("offline".into()));
        assert_eq!(judge(&rules(Some("5"), None), &failed, &day), asked);
        let mut careful = rules(None, None);
        careful.no_estimate = NoEstimate::Ask;
        let never = Estimate::None(Unknown::LedgerNeverRead);
        assert_eq!(judge(&careful, &never, &day), asked);
        assert_eq!(judge(&rules(Some("5"), None), &never, &day), Verdict::Allow);
    }

    #[test]
    fn a_dry_run_without_a_usable_figure_does_not_pass_a_cap() {
        let day = DayTotal::default();
        let asked = Verdict::Ask(vec![Reason::NotChecked]);
        let capped = rules(Some("5"), None);
        let mut script = dry(Some(0), 0);
        script.statement_type = Some("SCRIPT".into());
        let mut external = dry(Some(1 << 30), 1);
        external.accuracy = Accuracy::LowerBound;
        for run in [script, external, dry(Some(0), 1), dry(None, 1)] {
            let estimate = bigquery_estimate(&run, &capped);
            assert_eq!(judge(&capped, &estimate, &day), asked, "{estimate:?}");
            let free = rules(None, None);
            assert_eq!(judge(&free, &estimate, &day), Verdict::Allow);
        }
        let mut per_credit = capped;
        per_credit.price.as_mut().unwrap().per = Unit::Credit;
        let unpriced = bigquery_estimate(&dry(Some(1 << 40), 1), &per_credit);
        assert_eq!(judge(&per_credit, &unpriced, &day), asked);
    }

    #[test]
    fn asking_before_unknown_costs_includes_a_failed_check() {
        let mut careful = rules(None, None);
        careful.no_estimate = NoEstimate::Ask;
        let failed = Estimate::None(Unknown::CheckFailed("offline".into()));
        assert_eq!(
            judge(&careful, &failed, &DayTotal::default()),
            Verdict::Ask(vec![Reason::NotChecked])
        );
    }

    #[test]
    fn a_refusal_outside_the_session_is_not_an_answer() {
        let mut profile = ConnectionProfile::sql_login(
            "p",
            "host",
            "",
            sqlly_core::SecretRef {
                provider: sqlly_core::SecretProvider::InMemory,
                key: String::new(),
            },
        );
        profile.database_type = sqlly_core::DatabaseType::BigQuery;
        profile.warehouse = WarehouseSettings::default_for(profile.database_type);
        let refused = || Estimate::None(Unknown::Rejected("no table tmp".into()));
        assert_eq!(outside_session(refused(), &profile), refused());
        if let Some(WarehouseSettings::BigQuery(settings)) = profile.warehouse.as_mut() {
            settings.use_session = true;
        }
        assert!(matches!(
            outside_session(refused(), &profile),
            Estimate::None(Unknown::CheckFailed(_))
        ));
    }

    #[test]
    fn snowflake_shows_past_runs_or_nothing() {
        let mut rules = rules(None, None);
        rules.price.as_mut().unwrap().per = Unit::Credit;
        let mut past = PastCosts {
            read_at: DateTime::UNIX_EPOCH,
            days: 30,
            queries: Default::default(),
            by_id: Default::default(),
        };
        let ask = |past: Option<&PastCosts>, print: &str| {
            past_estimate(past, print, &rules, Warehouse::Snowflake)
        };
        assert_eq!(ask(None, "x"), Estimate::None(Unknown::LedgerNeverRead));
        assert!(matches!(
            ask(Some(&past), "x"),
            Estimate::None(Unknown::NoHistory { days: 30, .. })
        ));
        past.queries.insert(
            "x".into(),
            PastRuns {
                runs: 2,
                low: Decimal::ONE,
                high: Decimal::whole(2),
                last: None,
            },
        );
        assert!(matches!(
            ask(Some(&past), "x"),
            Estimate::Past { runs: 2, money: Some((_, high)), .. } if high == usd("12.5")
        ));
    }
}
