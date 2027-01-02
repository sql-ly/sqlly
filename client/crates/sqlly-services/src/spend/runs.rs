//! What this computer knows without asking the warehouse: the runs SQLly made
//! itself, and what earlier ledger reads said about past queries. No SQL text
//! is kept, only its fingerprint.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::path::Path;

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlly_core::{ConnectionProfile, DatabaseType, ServerStatistics};
use sqlly_lang::sqllex::{StrictLexer, TokenKind};
use uuid::Uuid;

use super::decimal::{Decimal, Money};
use super::ledger::Ledger;
use super::settings::SpendRules;

const RUNS_FILE: &str = "runs.jsonl";
/// Past this size the older half of the run log is dropped.
const MAX_LOG_BYTES: u64 = 4 * 1024 * 1024;

/// The same for two texts that differ only in white space, comments, keyword
/// case and a closing semicolon.
pub fn fingerprint(sql: &str, engine: DatabaseType) -> String {
    let mut words: Vec<String> = StrictLexer::tokenize(sql, engine.family())
        .iter()
        .filter(|t| !t.is_trivia())
        .map(|t| match t.kind {
            TokenKind::Keyword => t.text.to_ascii_uppercase(),
            _ => t.text.to_string(),
        })
        .collect();
    while words.last().is_some_and(|w| w == ";") {
        words.pop();
    }
    let digest = Sha256::digest(words.join(" ").as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// One statement SQLly ran, as the warehouse reported it at the end.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LocalRun {
    pub at: DateTime<Utc>,
    pub connection: Uuid,
    pub tab: String,
    pub query_id: String,
    pub fingerprint: String,
    #[serde(default)]
    pub bytes_billed: Option<u64>,
    /// Ran on a BigQuery reservation: slots paid for it, not bytes.
    #[serde(default)]
    pub on_reservation: bool,
    /// The script this statement belongs to. BigQuery reports a script's bytes
    /// on the script and again on each of its statements.
    #[serde(default)]
    pub part_of: Option<String>,
}

impl LocalRun {
    /// `None` for an engine this does not cover or a run without an id.
    pub fn new(
        profile: &ConnectionProfile,
        tab: &str,
        sql: &str,
        stats: &ServerStatistics,
        at: DateTime<Utc>,
    ) -> Option<Self> {
        super::Warehouse::of(profile.database_type)?;
        let raw: serde_json::Value = serde_json::from_str(&stats.raw_json).unwrap_or_default();
        Some(Self {
            at,
            connection: profile.id.0,
            tab: tab.to_string(),
            query_id: stats.request_id.clone().filter(|id| !id.is_empty())?,
            fingerprint: fingerprint(sql, profile.database_type),
            bytes_billed: stats.bytes_billed,
            on_reservation: raw["reservation_id"]
                .as_str()
                .is_some_and(|id| !id.is_empty()),
            part_of: raw["parentJobId"]
                .as_str()
                .filter(|id| !id.is_empty())
                .map(str::to_string),
        })
    }
}

pub fn record(dir: &Path, run: &LocalRun) -> std::io::Result<()> {
    // Locked: a line added while another window shortens the log would go.
    super::locked(dir, || append(dir, run))
}

fn append(dir: &Path, run: &LocalRun) -> std::io::Result<()> {
    let path = dir.join(RUNS_FILE);
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > MAX_LOG_BYTES) {
        let text = std::fs::read_to_string(&path)?;
        let cut = text[floor_boundary(&text, text.len() / 2)..]
            .find('\n')
            .map_or(text.len(), |n| {
                floor_boundary(&text, text.len() / 2) + n + 1
            });
        let kept = tempfile::NamedTempFile::new_in(dir)?;
        kept.as_file().write_all(&text.as_bytes()[cut..])?;
        kept.persist(&path).map_err(|e| e.error)?;
    }
    let mut line = serde_json::to_string(run).map_err(std::io::Error::other)?;
    line.push('\n');
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    // One write, so an interrupted one spoils one line at most.
    file.write_all(line.as_bytes())
}

fn floor_boundary(text: &str, mut at: usize) -> usize {
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// The runs of one connection, one per query id. A statement reported twice
/// keeps the larger figure: reports only grow. A line that cannot be read is
/// skipped (an interrupted write leaves half of one).
pub fn load(dir: &Path, connection: Uuid) -> std::io::Result<Vec<LocalRun>> {
    let text = match std::fs::read(dir.join(RUNS_FILE)) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut runs: Vec<LocalRun> = Vec::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    for run in text
        .lines()
        .filter_map(|line| serde_json::from_str::<LocalRun>(line).ok())
        .filter(|run| run.connection == connection)
    {
        if let Some(&at) = seen.get(&run.query_id) {
            let known = &mut runs[at];
            known.bytes_billed = known.bytes_billed.max(run.bytes_billed);
            known.on_reservation |= run.on_reservation;
            known.part_of = known.part_of.take().or(run.part_of);
        } else {
            seen.insert(run.query_id.clone(), runs.len());
            runs.push(run);
        }
    }
    Ok(runs)
}

/// What earlier runs of one query text cost.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PastRuns {
    pub runs: u64,
    pub low: Decimal,
    pub high: Decimal,
    pub last: Option<DateTime<Utc>>,
}

/// The part of the last ledger read worth keeping for the next run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PastCosts {
    pub read_at: DateTime<Utc>,
    pub days: u32,
    /// By fingerprint, in the warehouse's unit.
    pub queries: BTreeMap<String, PastRuns>,
    /// By query id, in the warehouse's unit.
    pub by_id: BTreeMap<String, Decimal>,
}

impl PastCosts {
    pub fn from_ledger(ledger: &Ledger) -> Self {
        let mut past = Self {
            read_at: ledger.read_at,
            days: ledger.days,
            queries: BTreeMap::new(),
            by_id: BTreeMap::new(),
        };
        for query in &ledger.queries {
            let Some(quantity) = query.quantity else {
                continue;
            };
            past.by_id.insert(query.id.clone(), quantity);
            let Some(print) = query.fingerprint.clone() else {
                continue;
            };
            let entry = past.queries.entry(print).or_insert(PastRuns {
                runs: 0,
                low: quantity,
                high: quantity,
                last: None,
            });
            entry.runs += 1;
            entry.low = entry.low.min(quantity);
            entry.high = entry.high.max(quantity);
            entry.last = entry.last.max(query.started);
        }
        past
    }

    fn path(dir: &Path, connection: Uuid) -> std::path::PathBuf {
        dir.join(format!("past-{connection}.json"))
    }

    pub fn save(&self, dir: &Path, connection: Uuid) -> std::io::Result<()> {
        crate::lance_util::write_json_atomic(&Self::path(dir, connection), self)
    }

    /// `None` when the ledger was never read here.
    pub fn load(dir: &Path, connection: Uuid) -> Option<Self> {
        let bytes = std::fs::read(Self::path(dir, connection)).ok()?;
        serde_json::from_slice(&bytes).ok()
    }
}

/// What this computer's runs on one connection cost on one UTC day.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DayTotal {
    pub runs: u64,
    /// `None` when no run has a known amount.
    pub spent: Option<Money>,
    /// Runs whose cost is not known, or not known yet.
    pub unknown: u64,
}

pub fn day_total(
    runs: &[LocalRun],
    past: Option<&PastCosts>,
    rules: &SpendRules,
    day: NaiveDate,
) -> DayTotal {
    let known: HashSet<&str> = runs.iter().map(|r| r.query_id.as_str()).collect();
    // A script has no reservation of its own; its statements name theirs.
    let scripts_on_slots: HashSet<&str> = runs
        .iter()
        .filter(|r| r.on_reservation)
        .filter_map(|r| r.part_of.as_deref())
        .collect();
    let mut total = DayTotal::default();
    for run in runs.iter().filter(|r| r.at.date_naive() == day) {
        // Already in its script's figure.
        if run.part_of.as_deref().is_some_and(|id| known.contains(id)) {
            continue;
        }
        total.runs += 1;
        if scripts_on_slots.contains(run.query_id.as_str()) {
            continue;
        }
        match run_cost(run, past, rules) {
            Some(cost) => {
                let so_far = total.spent.as_ref().map_or(Decimal::ZERO, |m| m.amount);
                match so_far.plus(cost.amount) {
                    Some(amount) => total.spent = Some(Money { amount, ..cost }),
                    None => total.unknown += 1,
                }
            }
            // Slots are paid for either way: nothing is missing.
            None if run.on_reservation || rules.pays_for_slots => {}
            None => total.unknown += 1,
        }
    }
    total
}

/// What one run cost, from its own report or from the last ledger read.
pub fn run_cost(run: &LocalRun, past: Option<&PastCosts>, rules: &SpendRules) -> Option<Money> {
    if run.on_reservation || rules.pays_for_slots {
        return None;
    }
    let price = rules.price.as_ref()?;
    match run.bytes_billed {
        Some(bytes) if price.per == super::Unit::Tib => price.for_bytes(bytes),
        _ => price.for_quantity(*past?.by_id.get(&run.query_id)?),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spend::Price;

    fn at(day: u32) -> DateTime<Utc> {
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 12, day, 9, 0, 0).unwrap()
    }

    fn run(id: &str, day: u32, bytes: Option<u64>) -> LocalRun {
        LocalRun {
            at: at(day),
            connection: Uuid::from_u128(1),
            tab: "Tab \"1\"\nx".into(),
            query_id: id.into(),
            fingerprint: String::new(),
            bytes_billed: bytes,
            on_reservation: false,
            part_of: None,
        }
    }

    fn rules() -> SpendRules {
        SpendRules {
            price: Price::bigquery_list("US"),
            ..Default::default()
        }
    }

    #[test]
    fn layout_does_not_change_a_fingerprint_but_a_literal_does() {
        let print = |sql: &str| fingerprint(sql, DatabaseType::Snowflake);
        let base = print("SELECT a FROM t WHERE b = 'x  y'");
        assert_eq!(
            base,
            print("select a\n  from t -- note\nwhere b = 'x  y';\n")
        );
        assert_ne!(base, print("SELECT a FROM t WHERE b = 'x y'"));
        assert_ne!(base, print("SELECT a FROM t WHERE b = 'X  Y'"));
    }

    #[test]
    fn the_log_merges_reports_and_survives_half_a_line() {
        let dir = tempfile::tempdir().unwrap();
        record(dir.path(), &run("a", 1, None)).unwrap();
        record(dir.path(), &run("a", 1, Some(10))).unwrap();
        let path = dir.path().join(RUNS_FILE);
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str("{\"at\": \"2026\n");
        std::fs::write(&path, text).unwrap();
        record(dir.path(), &run("b", 1, Some(5))).unwrap();
        let runs = load(dir.path(), Uuid::from_u128(1)).unwrap();
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].bytes_billed, Some(10));
        assert_eq!(runs[0].tab, "Tab \"1\"\nx");
        assert!(load(dir.path(), Uuid::from_u128(9)).unwrap().is_empty());
    }

    #[test]
    fn a_day_counts_its_own_runs_and_names_the_unknown_ones() {
        let runs = [
            run("a", 1, Some(1 << 40)),
            run("b", 1, None),
            run("c", 2, Some(1 << 40)),
        ];
        let total = day_total(&runs, None, &rules(), at(1).date_naive());
        assert_eq!((total.runs, total.unknown), (2, 1));
        assert_eq!(total.spent.unwrap().to_string(), "6.25 USD");
        let unpriced = day_total(&runs, None, &SpendRules::default(), at(1).date_naive());
        assert_eq!((unpriced.spent, unpriced.unknown), (None, 2));
    }

    #[test]
    fn a_script_is_counted_once() {
        let part = |id: &str| LocalRun {
            part_of: Some("s".into()),
            ..run(id, 1, Some(1 << 40))
        };
        let script = run("s", 1, Some(2 << 40));
        let day = at(1).date_naive();
        let total = day_total(&[part("a"), part("b"), script.clone()], None, &rules(), day);
        assert_eq!(total.runs, 1);
        assert_eq!(total.spent.unwrap().to_string(), "12.50 USD");
        // Cancelled before the script itself was reported.
        assert_eq!(day_total(&[part("a")], None, &rules(), day).runs, 1);
        let mut on_slots = part("a");
        on_slots.on_reservation = true;
        let total = day_total(&[on_slots, script], None, &rules(), day);
        assert_eq!((total.spent, total.unknown), (None, 0));
    }

    #[test]
    fn a_line_added_while_the_log_is_shortened_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let line = serde_json::to_string(&run("old", 1, None)).unwrap() + "\n";
        let lines = MAX_LOG_BYTES as usize / line.len() + 2;
        std::fs::write(dir.path().join(RUNS_FILE), line.repeat(lines)).unwrap();
        std::thread::scope(|scope| {
            for i in 0..8 {
                let dir = dir.path();
                scope.spawn(move || record(dir, &run(&format!("new-{i}"), 1, None)).unwrap());
            }
        });
        let runs = load(dir.path(), Uuid::from_u128(1)).unwrap();
        assert_eq!(runs.len(), 9);
    }

    #[test]
    fn a_reservation_run_has_no_amount() {
        let mut on_slots = run("a", 1, Some(1 << 40));
        on_slots.on_reservation = true;
        assert_eq!(run_cost(&on_slots, None, &rules()), None);
    }
}
