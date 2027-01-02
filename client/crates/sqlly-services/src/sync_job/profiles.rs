//! Saved sync profiles and receipts, one file each in the app's own folder.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};

use super::plan::SyncPlan;
use crate::datacompare::proof::canon::hex;

/// Where profiles are kept. `None` when this computer has no such folder.
pub fn profile_dir() -> Option<PathBuf> {
    dirs::config_dir().map(|dir| dir.join("SQLLY").join("sync-profiles"))
}

/// Where the receipt of every run is kept.
pub fn receipt_dir() -> Option<PathBuf> {
    dirs::config_dir().map(|dir| dir.join("SQLLY").join("sync-receipts"))
}

/// A file name for any profile name, on every system. The digest keeps names
/// apart that differ only in letters a file system drops.
fn file_name(name: &str) -> String {
    let plain: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .take(40)
        .collect();
    let digest = hex(&Sha256::digest(name.as_bytes())[..6]);
    format!("{}-{digest}.json", plain.to_ascii_lowercase())
}

/// All of the text or none of it: a cut file never replaces a good one.
pub fn write_whole(path: &Path, text: &str) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(text.as_bytes())?;
    file.persist(path).map_err(|error| error.error)?;
    Ok(())
}

pub fn save(dir: &Path, plan: &SyncPlan) -> std::io::Result<()> {
    write_whole(&dir.join(file_name(&plan.name)), &plan.to_json())
}

/// Every profile that can be read, by name. Files that cannot are counted, so
/// that a list with a gap does not look complete.
pub fn list(dir: &Path) -> (Vec<SyncPlan>, usize) {
    let mut unreadable = 0;
    let mut plans: Vec<SyncPlan> = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let plan = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| SyncPlan::from_json(&text).ok());
        match plan {
            Some(plan) => plans.push(plan),
            None => unreadable += 1,
        }
    }
    plans.sort_by_key(|plan| plan.name.to_lowercase());
    (plans, unreadable)
}

pub fn find(dir: &Path, name: &str) -> Option<SyncPlan> {
    let text = std::fs::read_to_string(dir.join(file_name(name))).ok()?;
    SyncPlan::from_json(&text).ok()
}

pub fn delete(dir: &Path, name: &str) -> std::io::Result<()> {
    std::fs::remove_file(dir.join(file_name(name)))
}

#[cfg(test)]
mod tests {
    use super::super::plan::tests::{plan, table};
    use super::*;

    #[test]
    fn profiles_with_hostile_names_stay_apart_and_inside_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["../../etc/passwd", "..-..-etc-passwd", "Ä", "ä", "CON"] {
            let mut plan = plan(vec![table("orders")]);
            plan.name = name.into();
            save(dir.path(), &plan).unwrap();
        }
        let (plans, unreadable) = list(dir.path());
        assert_eq!((plans.len(), unreadable), (5, 0));
        assert_eq!(find(dir.path(), "Ä").unwrap().name, "Ä");
        delete(dir.path(), "Ä").unwrap();
        assert!(find(dir.path(), "Ä").is_none());
        assert!(find(dir.path(), "ä").is_some());
    }

    #[test]
    fn a_damaged_profile_is_counted() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("broken.json"), "{").unwrap();
        assert_eq!(list(dir.path()), (vec![], 1));
        assert_eq!(list(&dir.path().join("absent")), (vec![], 0));
    }
}
