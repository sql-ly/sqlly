//! What warehouse queries cost: the check before a run, the ledger after it,
//! and the prices, caps and budgets both are judged by.
//!
//! No amount appears without a price, and every price says where it came
//! from. Nothing here reads a warehouse's records unless it was asked to:
//! those reads are billed too.

pub mod decimal;
pub mod gate;
pub mod ledger;
pub mod report;
pub mod runs;
pub mod sample;
pub mod settings;

pub use decimal::{Decimal, Money};
pub use settings::{Budget, NoEstimate, OverCap, Price, PriceOrigin, SpendBook, SpendRules, Unit};

use std::path::Path;

use chrono::Utc;
use sha2::{Digest, Sha256};
use sqlly_core::{ConnectionProfile, DatabaseType, ServerStatistics, WarehouseSettings};

use crate::audit_trail::{AuditAction, AuditEntry};

/// The warehouses this covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Warehouse {
    BigQuery,
    Snowflake,
    Databricks,
}

impl Warehouse {
    pub fn of(engine: DatabaseType) -> Option<Self> {
        match engine {
            DatabaseType::BigQuery => Some(Self::BigQuery),
            DatabaseType::Snowflake => Some(Self::Snowflake),
            DatabaseType::Databricks => Some(Self::Databricks),
            _ => None,
        }
    }

    /// What the service charges for.
    pub fn unit(self) -> Unit {
        match self {
            Self::BigQuery => Unit::Tib,
            Self::Snowflake => Unit::Credit,
            Self::Databricks => Unit::Dbu,
        }
    }

    pub fn engine(self) -> DatabaseType {
        match self {
            Self::BigQuery => DatabaseType::BigQuery,
            Self::Snowflake => DatabaseType::Snowflake,
            Self::Databricks => DatabaseType::Databricks,
        }
    }
}

/// Where the connection's settings, past costs and run log are kept.
/// `SQLLY_SPEND_DIR` overrides it, for tests.
pub fn data_dir() -> std::path::PathBuf {
    if let Some(dir) = std::env::var_os("SQLLY_SPEND_DIR").filter(|d| !d.is_empty()) {
        return dir.into();
    }
    dirs::data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("SQLLY")
        .join("spend")
}

/// Run `work` while no other SQLly writes in `dir`. Not to be nested.
fn locked<T>(dir: &Path, work: impl FnOnce() -> std::io::Result<T>) -> std::io::Result<T> {
    std::fs::create_dir_all(dir)?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("lock"))?;
    lock.lock()?;
    let done = work();
    drop(lock);
    done
}

/// The rules for `profile`. A price typed into the BigQuery connection
/// settings counts when none was entered here.
pub fn rules_for(book: &SpendBook, profile: &ConnectionProfile) -> SpendRules {
    let mut rules = book.rules(profile.id.0);
    if rules.price.is_none()
        && let Some(WarehouseSettings::BigQuery(settings)) = &profile.warehouse
        && let Some(cents) = settings.cents_per_tib
    {
        rules.price = Price::from_connection_cents(cents, settings.location.clone());
    }
    rules
}

/// The fingerprint of `sql` as this connection's engine reads it.
pub fn fingerprint_of(profile: &ConnectionProfile, sql: &str) -> String {
    runs::fingerprint(sql, profile.database_type)
}

/// Keep what a ledger read taught this computer: the tabs its rows came from,
/// past costs for the next check, and the account's own price when the user
/// entered none.
pub fn remember(
    dir: &Path,
    profile: &ConnectionProfile,
    ledger: &mut ledger::Ledger,
) -> std::io::Result<()> {
    let connection = profile.id.0;
    ledger.name_tabs(&runs::load(dir, connection)?);
    // Without the query records there is nothing newer than what is kept.
    if ledger.sources.iter().any(|s| s.lists_queries()) {
        runs::PastCosts::from_ledger(ledger).save(dir, connection)?;
    }
    let from_account = |price: &Price| matches!(price.origin, PriceOrigin::Account { .. });
    if let Some(price) = ledger.price.as_ref().filter(|p| from_account(p)) {
        SpendBook::change_in(dir, connection, |rules| {
            if rules.price.as_ref().is_none_or(from_account) {
                rules.price = Some(price.clone());
            }
        })?;
    }
    Ok(())
}

/// Add one finished statement to this computer's run log.
pub fn record_run(profile: &ConnectionProfile, tab: &str, sql: &str, stats: &ServerStatistics) {
    if !sqlly_core::release::is_released(sqlly_core::release::Feature::Spend) {
        return;
    }
    if let Some(run) = runs::LocalRun::new(profile, tab, sql, stats, Utc::now())
        && let Err(error) = runs::record(&data_dir(), &run)
    {
        tracing::warn!(%error, "the run could not be added to the spend log");
    }
}

/// Lower the byte limit sent with a BigQuery run to a blocking cap, so the
/// service itself refuses a run over it. An error when the cap cannot be
/// turned into bytes: the run must not start without it.
pub fn enforce_byte_cap(profile: &mut ConnectionProfile) -> std::io::Result<()> {
    if profile.database_type != DatabaseType::BigQuery {
        return Ok(());
    }
    let rules = rules_for(&SpendBook::load()?, profile);
    limit_bytes(profile, &rules)
}

fn limit_bytes(profile: &mut ConnectionProfile, rules: &SpendRules) -> std::io::Result<()> {
    if !rules.blocks_queries() {
        return Ok(());
    }
    let cap = rules
        .blocking_bytes()
        .ok_or_else(|| std::io::Error::other("the cap per query needs a price per TiB"))?;
    if !matches!(profile.warehouse, Some(WarehouseSettings::BigQuery(_))) {
        profile.warehouse = WarehouseSettings::default_for(DatabaseType::BigQuery);
    }
    if let Some(WarehouseSettings::BigQuery(settings)) = profile.warehouse.as_mut() {
        let known = settings.maximum_bytes_billed.unwrap_or(u64::MAX);
        settings.maximum_bytes_billed = Some(known.min(cap));
    }
    Ok(())
}

/// Write a refusal, an approval or a sent alert to the audit trail. The SQL
/// goes in as its hash only.
pub fn audit(profile: &ConnectionProfile, action: AuditAction, sql: Option<&str>, subject: &str) {
    let entry = AuditEntry {
        at: Utc::now(),
        action,
        actor: std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_default(),
        connection_id: Some(profile.id.0),
        connection_name: Some(profile.name.clone()),
        database: profile.database.clone(),
        sql_sha256: sql.map(|sql| {
            Sha256::digest(sql.as_bytes())
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect()
        }),
        sql_redacted: None,
        rows: None,
        subject: Some(subject.to_string()),
        reason: None,
    };
    if let Err(error) = crate::audit_trail::record(entry) {
        tracing::warn!(%error, "the spend decision could not be added to the audit trail");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::{SecretProvider, SecretRef};

    fn bigquery() -> ConnectionProfile {
        let mut profile = ConnectionProfile::sql_login(
            "p",
            "host",
            "",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: String::new(),
            },
        );
        profile.database_type = DatabaseType::BigQuery;
        profile
    }

    /// Runs itself a second time, so the folder can come from the environment.
    #[test]
    fn a_run_is_logged_only_when_spend_is_released() {
        const SECOND: &str = "SQLLY_TEST_RECORDS_A_RUN";
        if std::env::var_os(SECOND).is_some() {
            let stats = ServerStatistics {
                request_id: Some("job-1".into()),
                ..Default::default()
            };
            record_run(&bigquery(), "tab", "select 1", &stats);
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("spend");
        let done = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "spend::tests::a_run_is_logged_only_when_spend_is_released",
            ])
            .env(SECOND, "1")
            .env("SQLLY_SPEND_DIR", &dir)
            .output()
            .unwrap();
        assert!(done.status.success());
        assert!(String::from_utf8_lossy(&done.stdout).contains("1 passed"));
        let released = sqlly_core::release::is_released(sqlly_core::release::Feature::Spend);
        assert_eq!(dir.exists(), released);
    }

    #[test]
    fn a_blocking_cap_limits_the_run_or_stops_it() {
        let mut rules = SpendRules {
            query_cap: Decimal::parse("6.25"),
            over_cap: OverCap::Block,
            ..Default::default()
        };
        let mut profile = bigquery();
        assert!(limit_bytes(&mut profile, &rules).is_err(), "no price");
        rules.price = Price::bigquery_list("US");
        for limit in [None, Some(u64::MAX)] {
            if let Some(WarehouseSettings::BigQuery(settings)) = profile.warehouse.as_mut() {
                settings.maximum_bytes_billed = limit;
            }
            limit_bytes(&mut profile, &rules).unwrap();
            assert!(matches!(
                &profile.warehouse,
                Some(WarehouseSettings::BigQuery(settings))
                    if settings.maximum_bytes_billed.is_some_and(|bytes| bytes <= 1 << 40)
            ));
        }
    }

    #[test]
    fn a_ledger_without_its_queries_keeps_the_past_costs() {
        let dir = tempfile::tempdir().unwrap();
        let profile = bigquery();
        let known = runs::PastCosts {
            read_at: chrono::DateTime::UNIX_EPOCH,
            days: 30,
            queries: Default::default(),
            by_id: [("q".to_string(), Decimal::ONE)].into(),
        };
        known.save(dir.path(), profile.id.0).unwrap();
        let mut ledger = ledger::Ledger {
            warehouse: Warehouse::Snowflake,
            read_at: Utc::now(),
            days: 7,
            queries: Vec::new(),
            all_queries: 0,
            warehouses: Vec::new(),
            warehouses_cut: false,
            price: None,
            problems: Vec::new(),
            sources: vec![ledger::Source::SnowflakeWarehouses],
        };
        remember(dir.path(), &profile, &mut ledger).unwrap();
        assert_eq!(runs::PastCosts::load(dir.path(), profile.id.0), Some(known));
        ledger.sources = vec![ledger::Source::SnowflakeQueries];
        remember(dir.path(), &profile, &mut ledger).unwrap();
        let read = runs::PastCosts::load(dir.path(), profile.id.0).unwrap();
        assert!(read.by_id.is_empty());
    }
}
