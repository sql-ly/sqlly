//! Snapshots and plan history on this computer, readable only by this user.
//!
//! One folder per connection and database. Snapshots hold numbers only; plan
//! files hold the plan, which can contain values from the statement.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlly_core::ConnectionProfile;
use sqlly_intel::plans::{ExecutionPlan, plan_tree_rows};

use super::capture::{Captured, Origin};
use super::snapshot::Snapshot;

/// Folder override, for tests and for a computer with a small home folder.
pub const DIR_ENV: &str = "SQLLY_WORKLOAD_DIR";

/// Distinct plans kept for one statement.
pub const PLANS_PER_STATEMENT: usize = 12;

/// Snapshots older than this are dropped.
const KEEP_DAYS: i64 = 35;

/// One plan of a statement, and when it was seen.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlanRecord {
    pub first_seen: DateTime<Utc>,
    pub last_seen: DateTime<Utc>,
    pub origin: Origin,
    /// Same operators on the same tables and indexes, same shape.
    pub shape: String,
    /// Average time per call in the period shown when it was captured.
    pub mean_ms: Option<f64>,
    pub plans: Vec<ExecutionPlan>,
}

#[derive(Clone, Debug)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    /// The store for `profile`, or `None` when this computer has no data
    /// folder.
    pub fn for_profile(profile: &ConnectionProfile) -> Option<Self> {
        let root = std::env::var_os(DIR_ENV)
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .or_else(|| dirs::data_dir().map(|dir| dir.join("SQLLY").join("workload")))?;
        Some(Self::in_dir(&root, profile))
    }

    pub fn in_dir(root: &Path, profile: &ConnectionProfile) -> Self {
        let database = profile.database.as_deref().unwrap_or_default();
        Self {
            dir: root.join(format!("{}-{}", profile.id.0, &digest(database)[..12])),
        }
    }

    /// Save a snapshot and thin out old ones.
    pub fn save_snapshot(&self, snapshot: &Snapshot) -> std::io::Result<()> {
        let name = format!("snapshot-{:013}.json", snapshot.taken_at.timestamp_millis());
        write_private(&self.dir.join(name), &serde_json::to_vec(snapshot)?)?;
        for old in surplus(&self.snapshot_times(), snapshot.taken_at) {
            let name = format!("snapshot-{:013}.json", old.timestamp_millis());
            let _ = std::fs::remove_file(self.dir.join(name));
        }
        Ok(())
    }

    /// When snapshots were taken, oldest first.
    pub fn snapshot_times(&self) -> Vec<DateTime<Utc>> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut times: Vec<DateTime<Utc>> = entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name();
                let millis = name
                    .to_str()?
                    .strip_prefix("snapshot-")?
                    .strip_suffix(".json")?
                    .parse()
                    .ok()?;
                DateTime::from_timestamp_millis(millis)
            })
            .collect();
        times.sort();
        times
    }

    /// `None` when the file is gone or damaged: an unreadable baseline is no
    /// baseline.
    pub fn snapshot(&self, taken_at: DateTime<Utc>) -> Option<Snapshot> {
        let name = format!("snapshot-{:013}.json", taken_at.timestamp_millis());
        serde_json::from_slice(&std::fs::read(self.dir.join(name)).ok()?).ok()
    }

    fn plan_file(&self, statement: &str) -> PathBuf {
        self.dir
            .join(format!("plans-{}.json", &digest(statement)[..24]))
    }

    /// Known plans of a statement, the one seen last first.
    pub fn plans(&self, statement: &str) -> Vec<PlanRecord> {
        std::fs::read(self.plan_file(statement))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    fn save_plans(&self, statement: &str, records: &[PlanRecord]) -> std::io::Result<()> {
        write_private(&self.plan_file(statement), &serde_json::to_vec(records)?)
    }
}

/// Add what was captured to the statement's history. Returns every known
/// plan, the one seen last first, and why the history could not be saved.
pub fn remember(
    store: Option<&Store>,
    statement: &str,
    captured: &Captured,
    mean_ms: Option<f64>,
    now: DateTime<Utc>,
) -> (Vec<PlanRecord>, Option<String>) {
    let mut records = store
        .map(|store| store.plans(statement))
        .unwrap_or_default();
    let count = captured.plans.len() as i64;
    for (position, plans) in captured.plans.iter().enumerate() {
        // The first one was used last; a millisecond each keeps the order.
        let seen = now + Duration::milliseconds(count - position as i64);
        records = merge(
            records,
            PlanRecord {
                first_seen: seen,
                last_seen: seen,
                origin: captured.origin,
                shape: plan_shape(plans),
                // The average is the statement's, so with several plans it
                // belongs to none of them.
                mean_ms: mean_ms.filter(|_| count == 1),
                plans: plans.clone(),
            },
        );
    }
    let error = store.and_then(|store| store.save_plans(statement, &records).err());
    (records, error.map(|error| error.to_string()))
}

/// One with the shape and origin of a known plan updates it, so a list of
/// plans is a list of different plans.
fn merge(mut records: Vec<PlanRecord>, mut new: PlanRecord) -> Vec<PlanRecord> {
    if let Some(known) = records
        .iter()
        .position(|r| r.shape == new.shape && r.origin == new.origin)
    {
        let old = records.remove(known);
        new.first_seen = new.first_seen.min(old.first_seen);
        new.last_seen = new.last_seen.max(old.last_seen);
        new.mean_ms = new.mean_ms.or(old.mean_ms);
    }
    records.push(new);
    records.sort_by_key(|record| std::cmp::Reverse(record.last_seen));
    records.truncate(PLANS_PER_STATEMENT);
    records
}

/// Snapshots to drop: everything from the last two hours stays, then the
/// first of each hour for two days, then the first of each day.
fn surplus(times: &[DateTime<Utc>], now: DateTime<Utc>) -> Vec<DateTime<Utc>> {
    let mut kept = std::collections::HashSet::new();
    times
        .iter()
        .copied()
        .filter(|time| {
            let age = now - *time;
            if age < Duration::hours(2) {
                return false;
            }
            if age > Duration::days(KEEP_DAYS) {
                return true;
            }
            let hours = time.timestamp().div_euclid(3600);
            let slot = if age < Duration::hours(48) {
                (0, hours)
            } else {
                (1, hours.div_euclid(24))
            };
            !kept.insert(slot)
        })
        .collect()
}

/// Identifies a plan by what it does, not by its row counts or cost.
pub fn plan_shape(plans: &[ExecutionPlan]) -> String {
    let mut text = String::new();
    for plan in plans {
        for row in plan_tree_rows(plan) {
            let Some(node) = plan.nodes.iter().find(|node| node.id == row.node_id) else {
                continue;
            };
            text.push_str(&format!(
                "{}|{}|{}|{}|{}|{}\n",
                row.depth,
                node.physical_op,
                node.logical_op,
                node.schema.as_deref().unwrap_or_default(),
                node.relation.as_deref().unwrap_or_default(),
                node.index_name.as_deref().unwrap_or_default(),
            ));
        }
        text.push('\n');
    }
    digest(&text)
}

fn digest(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Replace `path` in one step; other users of this computer cannot read it.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let temporary = dir.join(format!(".{}.tmp", uuid::Uuid::new_v4()));
    let written = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        std::io::Write::write_all(&mut file, bytes)?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written
}

#[cfg(test)]
mod tests {
    use sqlly_core::DatabaseType;

    use super::super::snapshot::tests::{at, reading, statement};
    use super::super::testing::profile;
    use super::*;

    fn record(shape: &str, minute: i64) -> PlanRecord {
        PlanRecord {
            first_seen: at(minute),
            last_seen: at(minute),
            origin: Origin::Generic,
            shape: shape.into(),
            mean_ms: None,
            plans: Vec::new(),
        }
    }

    #[test]
    fn snapshots_survive_a_restart_and_stay_apart_per_database() {
        let dir = tempfile::tempdir().unwrap();
        let mut on = profile(DatabaseType::Postgres);
        let store = Store::in_dir(dir.path(), &on);
        let snapshot = Snapshot::of(&reading(0, vec![statement("1", 2.0, 3.0)]));
        store.save_snapshot(&snapshot).unwrap();
        let again = Store::in_dir(dir.path(), &on);
        assert_eq!(again.snapshot_times(), [at(0)]);
        assert_eq!(again.snapshot(at(0)), Some(snapshot));
        on.database = Some("other/../..".into());
        assert!(Store::in_dir(dir.path(), &on).snapshot_times().is_empty());
    }

    #[test]
    fn a_damaged_file_is_no_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::in_dir(dir.path(), &profile(DatabaseType::Postgres));
        store
            .save_snapshot(&Snapshot::of(&reading(0, vec![])))
            .unwrap();
        let file = store
            .dir
            .join(format!("snapshot-{:013}.json", at(0).timestamp_millis()));
        std::fs::write(file, b"{\"taken_at\":").unwrap();
        assert_eq!(store.snapshot(at(0)), None);
    }

    #[cfg(unix)]
    #[test]
    fn files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::in_dir(dir.path(), &profile(DatabaseType::Postgres));
        store.save_plans("1", &[record("a", 0)]).unwrap();
        let mode = std::fs::metadata(store.plan_file("1"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn captured_plans_keep_the_servers_order_without_a_folder() {
        let step = |operator: &str| {
            vec![ExecutionPlan {
                nodes: vec![sqlly_intel::plans::PlanNode {
                    physical_op: operator.into(),
                    ..Default::default()
                }],
                ..Default::default()
            }]
        };
        let captured = Captured {
            origin: Origin::Stored,
            sql: "SELECT 1".into(),
            plans: vec![step("Index Seek"), step("Table Scan")],
        };
        let (records, error) = remember(None, "1", &captured, Some(5.0), at(0));
        assert_eq!(error, None);
        let first: Vec<&str> = records
            .iter()
            .map(|r| r.plans[0].nodes[0].physical_op.as_str())
            .collect();
        assert_eq!(first, ["Index Seek", "Table Scan"]);
        // The statement's average belongs to neither plan.
        assert!(records.iter().all(|r| r.mean_ms.is_none()));
    }

    #[test]
    fn thinning_keeps_recent_hourly_and_daily_snapshots() {
        let now = at(0);
        let times = [
            now - Duration::days(40),
            now - Duration::days(10),
            now - Duration::days(10) + Duration::seconds(5),
            now - Duration::minutes(20),
            now - Duration::minutes(10),
            now,
        ];
        assert_eq!(surplus(&times, now), [times[0], times[2]]);
    }

    #[test]
    fn a_known_plan_is_updated_and_a_new_one_is_added() {
        let records = merge(vec![record("a", 0)], record("a", 10));
        assert_eq!(records.len(), 1);
        assert_eq!(
            (records[0].first_seen, records[0].last_seen),
            (at(0), at(10))
        );
        let records = merge(records, record("b", 20));
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].shape, "b");
        let many = (0..40).fold(Vec::new(), |all, n| merge(all, record(&n.to_string(), n)));
        assert_eq!(many.len(), PLANS_PER_STATEMENT);
        assert_eq!(many[0].shape, "39");
    }
}
