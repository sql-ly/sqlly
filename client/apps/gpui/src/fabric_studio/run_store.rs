//! Live job run history kept on disk, so runs stay readable after Fabric
//! stops listing them (it keeps about the last 100 finished runs per item).
//!
//! One file per Entra account (`<data_dir>/SQLLY/fabric-runs/<hash>.json`),
//! named by a hash of the account ID so an account never sees another
//! account's runs and the name does not reveal the user. Clear all data in
//! Settings removes the whole `<data_dir>/SQLLY` folder, this one included.
//! Only what Fabric returned about runs is stored (IDs, times, statuses,
//! error text); never a token. The sample tenant's history is never saved.
//! The file and its folder are readable by their owner only, and nothing
//! is kept when this computer has no per-user data folder.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use sqlly_fabric::run_history::{KEEP_DAYS, KEEP_PER_ITEM, RunHistory};

use super::store_fs;

/// Bumped if the file layout changes; other versions are ignored.
const FILE_VERSION: u32 = 1;

#[derive(serde::Serialize, serde::Deserialize)]
struct StoreFile {
    version: u32,
    history: RunHistory,
}

/// `<data_dir>/SQLLY/fabric-runs`; `None` when there is no data folder.
pub fn default_dir() -> Option<PathBuf> {
    store_fs::data_dir("fabric-runs")
}

fn file_for(dir: &Path, account_id: &str) -> PathBuf {
    dir.join(format!("{}.json", store_fs::account_stem(account_id)))
}

/// The account's stored history. A missing or other-version file reads as
/// empty: losing history must never block Fabric Studio. A file that does
/// not parse also reads as empty, and is set aside as `<name>.bad` so the
/// next save does not overwrite it.
pub fn load(dir: &Path, account_id: &str) -> RunHistory {
    let path = file_for(dir, account_id);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return RunHistory::default();
    };
    match serde_json::from_str::<StoreFile>(&text) {
        Ok(file) if file.version == FILE_VERSION => file.history,
        Ok(_) => RunHistory::default(),
        Err(_) => {
            store_fs::quarantine(&path);
            RunHistory::default()
        }
    }
}

/// Writes the account's history after dropping runs past the retention
/// window ([`KEEP_DAYS`] days, [`KEEP_PER_ITEM`] runs per item), through
/// [`store_fs::write_private_atomic`].
pub fn save(
    dir: &Path,
    account_id: &str,
    history: &RunHistory,
    now: DateTime<Utc>,
) -> std::io::Result<()> {
    let mut kept = history.clone();
    kept.prune(now, KEEP_DAYS, KEEP_PER_ITEM);
    let body = serde_json::to_string(&StoreFile {
        version: FILE_VERSION,
        history: kept,
    })
    .map_err(std::io::Error::other)?;
    store_fs::write_private_atomic(&file_for(dir, account_id), body.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, TimeZone};
    use sqlly_fabric::ResourceKey;
    use sqlly_fabric::jobs::{JobInstance, JobStatus};

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap()
    }

    fn history(runs: &[(&str, i64)]) -> RunHistory {
        let key = ResourceKey {
            workspace_id: "ws".into(),
            item_id: "pipe".into(),
        };
        let jobs: Vec<JobInstance> = runs
            .iter()
            .map(|(id, days)| JobInstance {
                id: id.to_string(),
                item: key.clone(),
                job_type: "Pipeline".into(),
                invoke_type: "Manual".into(),
                status: JobStatus::Failed,
                failure_code: Some("UserError".into()),
                failure_message: Some("Copy failed".into()),
                root_activity_id: None,
                start: Some(now() - Duration::days(*days)),
                end: None,
            })
            .collect();
        let mut h = RunHistory::default();
        h.merge(&jobs, std::slice::from_ref(&key), |_| (None, None), now());
        h
    }

    #[test]
    fn history_round_trips_per_account() {
        let dir = tempfile::tempdir().unwrap();
        let h = history(&[("a", 1), ("b", 40)]);
        save(dir.path(), "account-a", &h, now()).unwrap();
        assert_eq!(load(dir.path(), "account-a"), h);
        assert_eq!(
            load(dir.path(), "account-b"),
            RunHistory::default(),
            "accounts never share"
        );
    }

    #[test]
    fn saving_drops_runs_past_the_retention_window() {
        let dir = tempfile::tempdir().unwrap();
        let h = history(&[("new", 1), ("old", KEEP_DAYS + 5)]);
        save(dir.path(), "a", &h, now()).unwrap();
        let back = load(dir.path(), "a");
        let ids: Vec<&str> = back.runs.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["new"]);
    }

    #[test]
    fn the_file_holds_runs_but_not_the_account_or_a_token() {
        let dir = tempfile::tempdir().unwrap();
        save(dir.path(), "alex@contoso.com", &history(&[("a", 1)]), now()).unwrap();
        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap())
            .collect();
        assert_eq!(entries.len(), 1);
        let name = entries[0].file_name().to_string_lossy().into_owned();
        assert!(!name.contains("alex") && !name.contains("contoso"));
        let text = std::fs::read_to_string(entries[0].path()).unwrap();
        assert!(text.contains("Copy failed"), "error text is kept");
        for secret in ["alex", "Bearer", "access_token", "eyJ"] {
            assert!(!text.contains(secret), "{secret} must not be stored");
        }
    }

    #[test]
    fn a_damaged_or_foreign_file_reads_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(file_for(dir.path(), "a"), "{not json").unwrap();
        assert_eq!(load(dir.path(), "a"), RunHistory::default());
        std::fs::write(file_for(dir.path(), "a"), r#"{"version":99,"history":{}}"#).unwrap();
        assert_eq!(load(dir.path(), "a"), RunHistory::default());
    }

    #[test]
    fn a_file_that_does_not_parse_is_set_aside_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = file_for(dir.path(), "a");
        std::fs::write(&path, r#"{"version":1,"history":{"runs":["#).unwrap();
        assert_eq!(load(dir.path(), "a"), RunHistory::default());
        save(dir.path(), "a", &history(&[("new", 1)]), now()).unwrap();
        let bad = path.with_file_name(format!(
            "{}.bad",
            path.file_name().unwrap().to_string_lossy()
        ));
        assert!(
            std::fs::read_to_string(bad)
                .unwrap()
                .contains(r#""runs":["#),
            "the damaged file is still there to recover from"
        );
        assert_eq!(load(dir.path(), "a").runs.len(), 1);
    }

    #[test]
    fn clear_all_data_removes_the_history_folder() {
        let data = crate::app_data_reset::persisted_data_paths();
        let Some(dir) = default_dir() else {
            return;
        };
        assert!(
            data.iter().any(|root| dir.starts_with(root)),
            "{dir:?} must sit under a folder Clear all data removes: {data:?}"
        );
    }
}
