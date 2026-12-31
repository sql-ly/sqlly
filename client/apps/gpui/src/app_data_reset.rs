use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use sqlly_services::access_review::library_folder;
use sqlly_services::catalog::{
    catalog_root, chosen_catalog_root, former_catalog_root, stored_files,
};
use sqlly_services::dacpac::components::components_folder_in;
use sqlly_services::pending_reset::{DONE, PENDING, is_pending, marker as reset_marker_path};
use sqlly_services::security_simulator::{snapshot_key_lock, snapshots_folder};
use sqlly_ssrs::profiles::staging_folder_in;

/// The folders of the system that SQLLY keeps its own ones in. On macOS the
/// first three are one folder, on Linux data and local data are, and on
/// Windows data and settings are.
struct BaseFolders {
    data: PathBuf,
    config: Option<PathBuf>,
    data_local: Option<PathBuf>,
    cache: Option<PathBuf>,
    /// Where early builds kept the catalogs on Windows and Linux.
    former_catalogs: Option<PathBuf>,
}

impl BaseFolders {
    fn of_this_user() -> Self {
        Self {
            data: dirs::data_dir().unwrap_or_else(std::env::temp_dir),
            config: dirs::config_dir(),
            data_local: dirs::data_local_dir(),
            cache: dirs::cache_dir(),
            former_catalogs: former_catalog_root(),
        }
    }

    /// What SQLLY keeps below these folders. Whoever writes to one says where
    /// it is, so this list cannot name another place.
    ///
    /// The bridge, a program of its own, keeps its setup in the lowercase
    /// `sqlly` folder of the settings. On Linux that is another folder than
    /// `SQLLY` and stays. On macOS and Windows both names mean one folder, so
    /// the bridge's setup goes too, which [`takes_the_bridge`] tells the user.
    /// A folder the user chose for something is not listed.
    fn owned(&self) -> Vec<PathBuf> {
        let mut paths = vec![self.data.join("SQLLY")];
        if let Some(config) = &self.config {
            paths.push(config.join("SQLLY"));
        } else {
            paths.extend([
                PathBuf::from("connections.json"),
                PathBuf::from("entra-accounts.json"),
                PathBuf::from("intellisense-rules.jsonc"),
                PathBuf::from("query-ai-summary.json"),
            ]);
        }
        if let Some(local) = &self.data_local {
            paths.extend([
                library_folder(local),
                snapshots_folder(local),
                snapshot_key_lock(local),
                components_folder_in(local),
            ]);
        }
        paths.extend(self.cache.as_deref().map(staging_folder_in));
        paths.extend(self.former_catalogs.clone());
        paths
    }
}

/// Whether the bridge's setup is deleted along with SQLLY's own folders.
pub fn takes_the_bridge() -> bool {
    cfg!(any(target_os = "macos", windows))
}

/// Every filesystem root owned by SQLLY. Removing these roots, and our files
/// in a catalog folder the user chose, leaves the next launch with the same
/// on-disk state as a fresh install.
pub fn persisted_data_paths() -> Vec<PathBuf> {
    let mut paths = BaseFolders::of_this_user().owned();
    // SQLLY_CATALOG_DIR may be a shared parent selected by the user or
    // deployment environment, so it is never on this list.
    if chosen_catalog_root().is_none() {
        paths.push(catalog_root());
    }
    paths.push(crate::result_cache::base_dir());
    paths
}

/// Record the reset outside SQLLY's removable roots, then delete every current
/// persisted path. The marker intentionally remains until the next launch so
/// cleanup can remove any state recreated by a late background writer.
///
/// Once the marker is written the caller has to quit, also when a file is
/// still in use: the next launch tries again and names what is left. If the
/// app stayed open instead, that launch would delete what was set up since.
pub fn schedule_reset(credential_result: Result<(), String>) -> Result<(), String> {
    // Before the marker is there, so this app never asks itself to quit.
    CLEARED_HERE.store(true, Ordering::SeqCst);
    let scheduled = schedule_reset_at(
        credential_result,
        &reset_marker_path(),
        &persisted_data_paths(),
        chosen_catalog_root().as_deref(),
    );
    if scheduled.is_err() {
        CLEARED_HERE.store(false, Ordering::SeqCst);
    }
    scheduled
}

/// Whether this app is the one that wrote the marker and is about to quit.
static CLEARED_HERE: AtomicBool = AtomicBool::new(false);

static CLEARED_ELSEWHERE: Mutex<ClearedElsewhere> = Mutex::new(ClearedElsewhere { said: false });

/// Decides when an open app says that another one has cleared all data.
#[derive(Default)]
struct ClearedElsewhere {
    said: bool,
}

impl ClearedElsewhere {
    /// Once for each time the marker appears.
    fn has_to_say(&mut self, pending: bool, cleared_here: bool) -> bool {
        let say = pending && !cleared_here && !self.said;
        self.said = pending && (self.said || say);
        say
    }
}

/// Whether to ask the user to quit this app, because another one has cleared
/// all data and its cleanup is not over. Only looks at the marker: deleting
/// and removing the marker are left to the next start.
pub fn cleared_elsewhere() -> bool {
    let pending = is_pending(&reset_marker_path());
    let cleared_here = CLEARED_HERE.load(Ordering::SeqCst);
    CLEARED_ELSEWHERE
        .lock()
        .is_ok_and(|mut state| state.has_to_say(pending, cleared_here))
}

/// What tests delete in place of the data of whoever runs them.
#[cfg(test)]
pub(crate) mod stand_in {
    use std::cell::RefCell;
    use std::path::{Path, PathBuf};

    thread_local! {
        static FOLDER: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    }

    /// `folder` holds the file `sign-in` and the folder `SQLLY` from now on;
    /// the marker is `folder/marker`. Until the end of the thread.
    pub(crate) fn set(folder: &Path) {
        FOLDER.set(Some(folder.to_path_buf()));
    }

    /// Always an answer, so that a test which forgot [`set`] deletes nothing.
    pub(crate) fn delete() -> Option<Result<(), String>> {
        let folder = FOLDER.with_borrow(Clone::clone).expect("no stand-in set");
        let signed_out =
            std::fs::remove_file(folder.join("sign-in")).map_err(|error| error.to_string());
        Some(super::schedule_reset_at(
            signed_out,
            &folder.join("marker"),
            &[folder.join("SQLLY")],
            None,
        ))
    }
}

fn schedule_reset_at(
    credential_result: Result<(), String>,
    marker: &Path,
    paths: &[PathBuf],
    chosen_catalogs: Option<&Path>,
) -> Result<(), String> {
    credential_result?;
    if let Some(parent) = marker.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    std::fs::write(marker, PENDING).map_err(|error| error.to_string())?;
    let left = clear(paths, chosen_catalogs);
    if !left.is_empty() {
        tracing::warn!(?left, "the next start deletes what is still in use");
    }
    Ok(())
}

/// What a reset could not delete, for the message after the window opens.
#[derive(Debug, PartialEq, Eq)]
pub struct Unfinished {
    pub files: Vec<PathBuf>,
    /// Set when the marker still asks for a cleanup, so the next launch would
    /// delete everything again.
    pub marker: Option<PathBuf>,
    /// Catalogs in a folder the user chose that may be anyone's.
    pub unknown: Vec<PathBuf>,
    /// Another SQLLY was running, so nothing was deleted at this launch.
    pub other_running: bool,
}

impl Unfinished {
    const NAMED: usize = 10;

    /// One path per line, and how many more there are.
    fn list(files: &[PathBuf]) -> String {
        let mut lines: Vec<String> = files
            .iter()
            .take(Self::NAMED)
            .map(|path| path.display().to_string())
            .collect();
        if files.len() > Self::NAMED {
            lines.push(crate::localization::format(
                "shell.commands.reset_unfinished_more",
                &[("count", &(files.len() - Self::NAMED).to_string())],
            ));
        }
        lines.join("\n")
    }

    pub fn title(&self) -> String {
        let only_unknown = self.files.is_empty() && self.marker.is_none() && !self.other_running;
        crate::localization::text(if only_unknown {
            "shell.commands.reset_unknown_title"
        } else {
            "shell.commands.reset_unfinished_title"
        })
    }

    pub fn message(&self) -> String {
        let mut parts = Vec::new();
        if self.other_running {
            parts.push(crate::localization::text(
                "shell.commands.reset_unfinished_running",
            ));
        }
        for (key, files) in [
            ("shell.commands.reset_unfinished_files", &self.files),
            ("shell.commands.reset_unknown_files", &self.unknown),
        ] {
            if !files.is_empty() {
                parts.push(crate::localization::format(
                    key,
                    &[("files", &Self::list(files))],
                ));
            }
        }
        if let Some(marker) = &self.marker {
            parts.push(crate::localization::format(
                "shell.commands.reset_unfinished_marker",
                &[("path", &marker.display().to_string())],
            ));
        }
        parts.join("\n\n")
    }
}

static UNFINISHED: Mutex<Option<Unfinished>> = Mutex::new(None);

/// What the reset at this launch could not delete. Answers once, so only the
/// first window says it.
pub fn take_unfinished() -> Option<Unfinished> {
    UNFINISHED.lock().ok()?.take()
}

/// How often, and how far apart, a file in use is tried again: three seconds.
const TRIES: u32 = 12;
const PAUSE: Duration = Duration::from_millis(250);

/// Complete a requested reset before application state is loaded. The app
/// starts in any case, and nothing is deleted again without a new question;
/// [`take_unfinished`] says what is left.
///
/// With another SQLLY still running nothing is deleted: that would take the
/// files away under it. Waiting for it to end is no way out either, because a
/// later cleanup would take along what this one has set up until then.
pub fn finish_pending_reset(other_running: bool) {
    let unfinished = finish_pending_reset_at(
        &reset_marker_path(),
        &persisted_data_paths(),
        chosen_catalog_root().as_deref(),
        other_running,
        PAUSE,
    );
    if let Some(unfinished) = unfinished {
        tracing::error!(?unfinished, "could not delete all app data");
        // The first window names a marker that is stuck; it is not another app's.
        if unfinished.marker.is_some()
            && let Ok(mut state) = CLEARED_ELSEWHERE.lock()
        {
            state.said = true;
        }
        if let Ok(mut slot) = UNFINISHED.lock() {
            *slot = Some(unfinished);
        }
    }
}

fn finish_pending_reset_at(
    marker: &Path,
    paths: &[PathBuf],
    chosen_catalogs: Option<&Path>,
    other_running: bool,
    pause: Duration,
) -> Option<Unfinished> {
    let missing = |error: &std::io::Error| error.kind() == ErrorKind::NotFound;
    let asked = retry(
        pause,
        || std::fs::read(marker),
        |read| read.as_ref().err().is_none_or(missing),
    );
    let mut unknown = Vec::new();
    let mut stopped = false;
    let left = match asked {
        Ok(text) if text == PENDING && other_running => {
            stopped = true;
            Vec::new()
        }
        Ok(text) if text == PENDING => {
            let left = retry(pause, || clear(paths, chosen_catalogs), Vec::is_empty);
            unknown = chosen_catalogs
                .map(|root| stored_files(root).unknown)
                .unwrap_or_default();
            left
        }
        Err(error) if missing(&error) => return None,
        // Unreadable, or that cleanup is over: delete nothing, now or later.
        _ => Vec::new(),
    };
    let settled = retry(pause, || settle(marker), |settled| *settled);
    let said = stopped || !left.is_empty() || !unknown.is_empty() || !settled;
    said.then(|| Unfinished {
        other_running: stopped,
        files: left,
        unknown,
        marker: (!settled).then(|| marker.to_path_buf()),
    })
}

/// Repeats `attempt`, with pauses, until it is `done` or [`TRIES`] are over.
fn retry<T>(pause: Duration, attempt: impl Fn() -> T, done: impl Fn(&T) -> bool) -> T {
    let mut result = attempt();
    for _ in 0..TRIES {
        if done(&result) {
            break;
        }
        std::thread::sleep(pause);
        result = attempt();
    }
    result
}

/// Makes sure that no later launch cleans up because of this marker.
fn settle(marker: &Path) -> bool {
    std::fs::remove_file(marker).is_ok() || std::fs::write(marker, DONE).is_ok()
}

/// Deletes the folders of ours as a whole, and only our own files in a catalog
/// folder that the user chose. Returns what is left.
fn clear(paths: &[PathBuf], chosen_catalogs: Option<&Path>) -> Vec<PathBuf> {
    let mut all = paths.to_vec();
    all.extend(
        chosen_catalogs
            .map(|root| stored_files(root).ours)
            .unwrap_or_default(),
    );
    clear_paths(&all)
}

fn clear_paths(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut left = Vec::new();
    for path in paths {
        remove(path, &mut left);
    }
    // Two of the paths can lead to one file, on macOS and Windows also with
    // `sqlly` and `SQLLY`.
    let mut seen = std::collections::HashSet::new();
    left.retain(|path: &PathBuf| {
        let folder = path.parent().map(|folder| {
            folder
                .canonicalize()
                .unwrap_or_else(|_| folder.to_path_buf())
        });
        seen.insert((folder, path.file_name().map(ToOwned::to_owned)))
    });
    left
}

/// Removes a file, a link as a link, or a folder with all that is in it. One
/// file in use does not keep the others: only what could not go is added to
/// `left`. Only a path that is not found counts as gone.
fn remove(path: &Path, left: &mut Vec<PathBuf>) {
    // Asks about a link itself, so one that leads nowhere is found too.
    let found = match std::fs::symlink_metadata(path) {
        Ok(found) => found,
        Err(error) if error.kind() == ErrorKind::NotFound => return,
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "could not look at");
            left.push(path.to_path_buf());
            return;
        }
    };
    let removed = if found.is_dir() {
        std::fs::remove_dir_all(path).or_else(|_| {
            let before = left.len();
            let mut unread = Ok(());
            for entry in std::fs::read_dir(path)? {
                match entry {
                    Ok(entry) => remove(&entry.path(), left),
                    Err(error) => unread = Err(error),
                }
            }
            unread?;
            if left.len() > before {
                return Ok(());
            }
            // Its own error: the first one may be about a file that is gone.
            std::fs::remove_dir(path)
        })
    } else if found.is_symlink() {
        // Windows removes a link to a folder as a folder.
        std::fs::remove_file(path).or_else(|error| std::fs::remove_dir(path).map_err(|_| error))
    } else {
        std::fs::remove_file(path)
    };
    if let Err(error) = removed
        && error.kind() != ErrorKind::NotFound
    {
        tracing::warn!(path = %path.display(), %error, "could not delete");
        left.push(path.to_path_buf());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clear_paths_removes_files_directories_and_nested_targets() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data/SQLLY");
        let config = temp.path().join("config/SQLLY");
        let catalog = data.join("Catalogs");
        std::fs::create_dir_all(&catalog).unwrap();
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(data.join("preferences.json"), "prefs").unwrap();
        std::fs::write(catalog.join("catalog.sqlite"), "catalog").unwrap();
        std::fs::write(config.join("connections.json"), "servers").unwrap();

        assert!(clear_paths(&[data.clone(), config.clone(), catalog]).is_empty());

        assert!(!data.exists());
        assert!(!config.exists());
    }

    #[test]
    fn clear_paths_ignores_missing_targets() {
        let temp = tempfile::tempdir().unwrap();
        assert!(clear_paths(&[temp.path().join("not-created")]).is_empty());
    }

    #[test]
    fn clear_paths_removes_fallback_files() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("connections.json");
        std::fs::write(&file, "servers").unwrap();

        assert!(clear_paths(std::slice::from_ref(&file)).is_empty());

        assert!(!file.exists());
    }

    #[test]
    fn configured_paths_cover_data_config_and_catalog() {
        let paths = persisted_data_paths();
        assert!(paths.len() >= 3);
        assert!(
            paths
                .iter()
                .any(|path| path.ends_with(std::path::Path::new("SQLLY")))
        );
        assert!(
            paths
                .iter()
                .any(|path| path.ends_with(std::path::Path::new("Catalogs")))
        );
        assert!(
            paths
                .iter()
                .any(|path| path.ends_with(std::path::Path::new("result-cache")))
        );
    }

    #[test]
    fn credential_failure_does_not_schedule_or_delete_files() {
        let temp = tempfile::tempdir().unwrap();
        let marker = temp.path().join("reset-pending");
        let data = temp.path().join("SQLLY");
        std::fs::create_dir(&data).unwrap();
        std::fs::write(data.join("connections.json"), "servers").unwrap();

        let result = schedule_reset_at(
            Err("keychain unavailable".into()),
            &marker,
            std::slice::from_ref(&data),
            None,
        );

        assert!(result.is_err());
        assert!(!marker.exists());
        assert!(data.exists());
    }

    #[test]
    fn scheduled_reset_is_repeated_and_marker_removed_on_next_launch() {
        let temp = tempfile::tempdir().unwrap();
        let marker = temp.path().join("reset-pending");
        let data = temp.path().join("SQLLY");
        std::fs::create_dir(&data).unwrap();

        schedule_reset_at(Ok(()), &marker, std::slice::from_ref(&data), None).unwrap();
        assert!(marker.exists());
        assert!(!data.exists());

        // Simulate a late background writer recreating app state before quit.
        std::fs::create_dir(&data).unwrap();
        std::fs::write(data.join("workspace-session.json"), "late write").unwrap();
        assert_eq!(
            finish_pending_reset_at(
                &marker,
                std::slice::from_ref(&data),
                None,
                false,
                Duration::ZERO
            ),
            None
        );

        assert!(!marker.exists());
        assert!(!data.exists());
    }

    #[test]
    fn an_open_app_says_once_that_another_one_cleared_the_data() {
        let mut state = ClearedElsewhere::default();
        let mut say = |pending, here| state.has_to_say(pending, here);
        assert!(!say(false, false));
        // The one that cleared it is just quitting.
        assert!(!say(true, true));
        assert!(say(true, false));
        assert!(!say(true, false));
        // That cleanup is over, and someone clears the data again.
        assert!(!say(false, false));
        assert!(say(true, false));
        assert!(!say(true, false));
    }

    #[test]
    fn nothing_is_deleted_under_another_app_or_after_it() {
        let temp = tempfile::tempdir().unwrap();
        let marker = temp.path().join("reset-pending");
        std::fs::write(&marker, PENDING).unwrap();
        let file = write(temp.path().join("SQLLY/connections.json"));
        let paths = [file.parent().unwrap().to_path_buf()];

        let left = finish_pending_reset_at(&marker, &paths, None, true, Duration::ZERO);
        let left = left.expect("the user has to know");
        assert!(left.other_running);
        assert!(!left.message().is_empty());
        assert!(!marker.exists());

        assert_eq!(
            finish_pending_reset_at(&marker, &paths, None, false, Duration::ZERO),
            None
        );
        assert!(file.exists());
    }

    #[test]
    fn a_marker_of_an_earlier_cleanup_deletes_nothing() {
        let temp = tempfile::tempdir().unwrap();
        let marker = temp.path().join("reset-pending");
        let file = write(temp.path().join("SQLLY/connections.json"));
        let paths = [file.parent().unwrap().to_path_buf()];
        for text in [DONE, b""] {
            std::fs::write(&marker, text).unwrap();
            assert_eq!(
                finish_pending_reset_at(&marker, &paths, None, false, Duration::ZERO),
                None
            );
            assert!(file.exists());
            assert!(!marker.exists());
        }
    }

    /// A folder without write permission keeps its files, as an open file does
    /// on Windows. Returns false for root, whom nothing stops.
    #[cfg(unix)]
    fn lock_folder(folder: &Path, locked: bool) -> bool {
        use std::os::unix::fs::PermissionsExt;
        let mode = if locked { 0o500 } else { 0o700 };
        std::fs::set_permissions(folder, std::fs::Permissions::from_mode(mode)).unwrap();
        !locked || std::fs::write(folder.join("probe"), "x").is_err()
    }

    #[cfg(unix)]
    #[test]
    fn a_blocked_file_is_named_and_never_deleted_later() {
        let temp = tempfile::tempdir().unwrap();
        let marker = temp.path().join("reset-pending");
        let data = temp.path().join("SQLLY");
        let blocked = write(data.join("a-open/history.db"));
        let free = [
            write(data.join("connections.json")),
            write(data.join("z-later/notes.json")),
        ];
        let open = blocked.parent().unwrap();
        if !lock_folder(open, true) {
            return;
        }
        // The nested path is listed too, and is named once all the same.
        let paths = [data.clone(), open.to_path_buf()];

        // Quits although a file is in use, so nothing new is set up before the
        // second cleanup.
        assert_eq!(schedule_reset_at(Ok(()), &marker, &paths, None), Ok(()));
        assert!(marker.exists());

        let left = finish_pending_reset_at(&marker, &paths, None, false, Duration::ZERO);
        lock_folder(open, false);
        let expected = Unfinished {
            files: vec![blocked.clone()],
            marker: None,
            unknown: Vec::new(),
            other_running: false,
        };
        assert_eq!(left, Some(expected));
        assert!(!marker.exists());
        for file in free {
            assert!(!file.exists(), "{} is left", file.display());
        }

        // The file is free now, and the user has set something up.
        let new = write(data.join("connections.json"));
        assert_eq!(
            finish_pending_reset_at(&marker, &paths, None, false, Duration::ZERO),
            None
        );
        assert!(new.exists());
        assert!(blocked.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_marker_that_cannot_be_removed_says_that_it_is_done() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("data");
        let marker = write(folder.join("reset-pending"));
        std::fs::write(&marker, PENDING).unwrap();
        let data = temp.path().join("SQLLY");
        write(data.join("connections.json"));
        let paths = [data.clone()];
        if !lock_folder(&folder, true) {
            return;
        }

        let left = finish_pending_reset_at(&marker, &paths, None, false, Duration::ZERO);
        let new = write(data.join("connections.json"));
        let later = finish_pending_reset_at(&marker, &paths, None, false, Duration::ZERO);
        lock_folder(&folder, false);

        assert_eq!((left, later), (None, None));
        assert_eq!(std::fs::read(&marker).unwrap(), DONE);
        assert!(new.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_marker_that_cannot_be_changed_at_all_is_named() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("data");
        let marker = write(folder.join("reset-pending"));
        std::fs::write(&marker, PENDING).unwrap();
        std::fs::set_permissions(&marker, std::fs::Permissions::from_mode(0o400)).unwrap();
        if !lock_folder(&folder, true) {
            return;
        }

        let left = finish_pending_reset_at(&marker, &[], None, false, Duration::ZERO);
        lock_folder(&folder, false);

        let left = left.expect("the user has to know");
        assert_eq!(left.marker.as_ref(), Some(&marker));
        assert!(left.message().contains(&marker.display().to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_marker_deletes_nothing_now_or_later() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let marker = temp.path().join("reset-pending");
        std::fs::write(&marker, PENDING).unwrap();
        std::fs::set_permissions(&marker, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&marker).is_ok() {
            return;
        }
        let file = write(temp.path().join("SQLLY/connections.json"));
        let paths = [file.parent().unwrap().to_path_buf()];
        assert_eq!(
            finish_pending_reset_at(&marker, &paths, None, false, Duration::ZERO),
            None
        );
        assert!(file.exists());
        assert!(!marker.exists());
    }

    #[test]
    fn the_message_names_ten_files_and_counts_the_rest() {
        let left = Unfinished {
            files: (0..13)
                .map(|n| PathBuf::from(format!("/d/f{n}.db")))
                .collect(),
            marker: None,
            unknown: Vec::new(),
            other_running: false,
        };
        let message = left.message();
        assert!(message.contains("/d/f9.db"));
        assert!(!message.contains("/d/f10.db"));
        let more =
            crate::localization::format("shell.commands.reset_unfinished_more", &[("count", "3")]);
        assert!(message.contains(&more), "{message}");
    }

    #[test]
    fn a_catalog_that_may_be_anyones_is_not_called_ours() {
        let unknown = Unfinished {
            files: Vec::new(),
            marker: None,
            unknown: vec![PathBuf::from("/d/other.sqlite")],
            other_running: false,
        };
        let both = Unfinished {
            files: vec![PathBuf::from("/d/ours.db")],
            marker: None,
            unknown: unknown.unknown.clone(),
            other_running: false,
        };
        assert!(unknown.message().contains("/d/other.sqlite"));
        assert!(both.message().ends_with(&unknown.message()));
        assert_ne!(unknown.title(), both.title());
    }

    #[cfg(unix)]
    #[test]
    fn what_cannot_be_looked_at_is_not_gone() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        // The same name in two folders is two things that are left.
        let files = ["a/SQLLY", "b/SQLLY"].map(|name| write(temp.path().join(name)));
        let mode = |mode| {
            for file in &files {
                let mode = std::fs::Permissions::from_mode(mode);
                std::fs::set_permissions(file.parent().unwrap(), mode).unwrap();
            }
        };
        mode(0o000);
        let hidden = files[0].symlink_metadata().is_err();
        let left = clear_paths(&files);
        mode(0o700);
        if hidden {
            assert_eq!(left, files);
        }
    }

    /// The folders of each system, below a folder of the test. Never the real
    /// ones: `dirs` takes no notice of the environment on Windows.
    fn layouts(home: &Path) -> [(&'static str, BaseFolders); 3] {
        let folders = |data: &str, config: &str, data_local: &str, cache: &str| BaseFolders {
            data: home.join(data),
            config: Some(home.join(config)),
            data_local: Some(home.join(data_local)),
            cache: Some(home.join(cache)),
            former_catalogs: Some(home.join("Library/Application Support/SQLLY/Catalogs")),
        };
        let support = "Library/Application Support";
        let (roaming, local) = ("AppData/Roaming", "AppData/Local");
        [
            (
                "macOS",
                folders(support, support, support, "Library/Caches"),
            ),
            ("Windows", folders(roaming, roaming, local, local)),
            (
                "Linux",
                folders(".local/share", ".config", ".local/share", ".cache"),
            ),
        ]
    }

    fn write(path: PathBuf) -> PathBuf {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "x").unwrap();
        path
    }

    #[test]
    fn everything_of_ours_goes_and_everything_else_stays_on_every_system() {
        for n in 0..3 {
            let home = tempfile::tempdir().unwrap();
            let home = home.path();
            let (system, base) = layouts(home).into_iter().nth(n).unwrap();
            let config = base.config.clone().unwrap();
            let local = base.data_local.clone().unwrap();
            let cache = base.cache.clone().unwrap();

            let ours = [
                write(base.data.join("SQLLY/workspace-session.json")),
                write(config.join("SQLLY/connections.json")),
                write(library_folder(&local).join("a.sqlly-review")),
                write(snapshots_folder(&local).join("a.snapshot")),
                write(snapshot_key_lock(&local)),
                write(components_folder_in(&local).join("1.0/tool.dll")),
                write(staging_folder_in(&cache).join("run/report.rdl")),
                write(base.former_catalogs.clone().unwrap().join("a.sqlite")),
            ];
            let not_ours = [
                write(base.data.join("OtherApp/data.json")),
                write(config.join("OtherApp/settings.json")),
                write(local.join("OtherApp/data.json")),
                write(cache.join("OtherApp/cache.bin")),
                write(home.join("Documents/2026 Q4 evidence/report.html")),
                write(home.join("Documents/reports/sales.rdl")),
                // A components folder that the user chose.
                write(home.join("tools/dacpac/1.0/tool.dll")),
            ];

            assert!(clear_paths(&base.owned()).is_empty());

            for path in ours {
                assert!(!path.exists(), "{system}: {} is left", path.display());
            }
            for path in not_ours {
                assert!(path.exists(), "{system}: {} is gone", path.display());
            }
        }
    }

    #[test]
    fn a_chosen_catalog_folder_loses_only_our_files() {
        use sqlly_ai::catalog::{CatalogScope, CatalogStore};
        let home = tempfile::tempdir().unwrap();
        let marker = home.path().join("reset-pending");
        let data = write(home.path().join("SQLLY/preferences.json"));
        let paths = [data.parent().unwrap().to_path_buf()];
        let chosen = home.path().join("shared");
        let scope = CatalogScope {
            root: chosen.clone(),
            connection_fingerprint: "srv|1433|sql".into(),
            database: Some("Sales".into()),
        };
        drop(CatalogStore::open(&scope).unwrap());
        let unknown = write(chosen.join("Catalogs/other.sqlite"));
        let foreign = [
            write(chosen.join("budget.xlsx")),
            write(chosen.join("other.sqlite")),
            write(chosen.join("project/data.sqlite")),
            unknown.clone(),
            write(chosen.join("Catalogs/keep/notes.txt")),
            write(chosen.join("DataModels/package.json")),
        ];

        schedule_reset_at(Ok(()), &marker, &paths, Some(&chosen)).unwrap();
        assert!(!scope.db_path().exists());
        assert!(!data.exists());

        // A late writer brings it back before the program ends.
        drop(CatalogStore::open(&scope).unwrap());
        assert_eq!(
            finish_pending_reset_at(&marker, &paths, Some(&chosen), false, Duration::ZERO),
            Some(Unfinished {
                files: Vec::new(),
                marker: None,
                unknown: vec![unknown],
                other_running: false,
            })
        );
        assert!(!scope.db_path().exists());
        for path in foreign {
            assert!(path.exists(), "{} is gone", path.display());
        }
    }

    /// The question says so exactly where both names mean one folder.
    #[test]
    fn the_question_names_the_bridge_where_its_setup_goes() {
        let home = tempfile::tempdir().unwrap();
        let bridge = write(home.path().join("sqlly/bridge.toml"));
        assert!(clear_paths(&[home.path().join("SQLLY")]).is_empty());
        if cfg!(any(target_os = "macos", windows)) && bridge.exists() {
            return; // A disk that tells the two names apart.
        }
        assert_eq!(!bridge.exists(), takes_the_bridge());
    }

    #[test]
    fn the_bridge_keeps_its_files_on_linux() {
        let home = tempfile::tempdir().unwrap();
        let (_, linux) = layouts(home.path()).into_iter().nth(2).unwrap();
        let config = linux.config.clone().unwrap();
        let bridge = [
            config.join("sqlly/bridge.toml"),
            config.join("sqlly/bridge.machine-id"),
            config.join("sqlly/bridge-secrets/identity"),
            // Written by the engine that the bridge starts.
            linux.data.join("sqlly/sqlly-engine.log"),
        ];
        // By name, which says the same on a disk that ignores case.
        for path in linux.owned() {
            for file in &bridge {
                assert!(!file.starts_with(&path), "{} covers it", path.display());
            }
        }

        write(home.path().join("case"));
        if home.path().join("CASE").exists() {
            return;
        }
        for file in &bridge {
            write(file.clone());
        }
        write(config.join("SQLLY/connections.json"));
        write(linux.data.join("SQLLY/preferences.json"));
        assert!(clear_paths(&linux.owned()).is_empty());
        assert!(!config.join("SQLLY").exists());
        for file in &bridge {
            assert!(file.exists(), "{} is gone", file.display());
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_removed_and_what_it_leads_to_stays() {
        use std::os::unix::fs::symlink;
        let home = tempfile::tempdir().unwrap();
        // Windows' folders, because there `sqlly` is not inside a folder that goes as a whole.
        let (_, base) = layouts(home.path()).into_iter().nth(1).unwrap();
        let local = base.data_local.clone().unwrap();
        let elsewhere = write(home.path().join("elsewhere/a.sqlly-review"));
        std::fs::create_dir_all(local.join("sqlly")).unwrap();
        symlink(elsewhere.parent().unwrap(), library_folder(&local)).unwrap();
        symlink(home.path().join("nowhere"), snapshots_folder(&local)).unwrap();

        assert!(clear_paths(&base.owned()).is_empty());

        assert!(elsewhere.exists());
        for link in [library_folder(&local), snapshots_folder(&local)] {
            assert!(
                link.symlink_metadata().is_err(),
                "{} is left",
                link.display()
            );
        }
    }

    /// Data and settings are below `SQLLY`, which goes as a whole. These other
    /// folders are not, so whoever starts to use one has to add it above.
    #[test]
    fn every_use_of_another_system_folder_is_known() {
        fn look(folder: &Path, root: &Path, found: &mut Vec<String>) {
            for entry in std::fs::read_dir(folder).expect("the sources") {
                let path = entry.expect("an entry").path();
                let name = path.to_string_lossy().replace('\\', "/");
                if path.is_dir() {
                    if !name.ends_with("/tests") && !name.ends_with("/target") {
                        look(&path, root, found);
                    }
                } else if name.ends_with(".rs") && !name.ends_with("tests.rs") {
                    let source = std::fs::read_to_string(&path).expect("a source file");
                    let uses = ["data_local", "cache", "config_local", "state", "preference"];
                    if uses
                        .iter()
                        .any(|f| source.contains(&format!("dirs::{f}_dir")))
                    {
                        let short = path.strip_prefix(root).expect("below the root");
                        found.push(short.to_string_lossy().replace('\\', "/"));
                    }
                }
            }
        }
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut found = Vec::new();
        look(&root.join("apps/cli/src"), &root, &mut found);
        look(&root.join("apps/gpui/src"), &root, &mut found);
        look(&root.join("crates"), &root, &mut found);
        found.sort();
        assert_eq!(
            found,
            [
                // The log of an engine that the bridge starts on Linux. Not ours to remove.
                "apps/cli/src/engine/log.rs",
                "apps/gpui/src/app_data_reset.rs",
                // Kusto.Explorer's own folder, which is only read.
                "apps/gpui/src/kusto_studio/saved_queries/files.rs",
                "crates/sqlly-services/src/access_review/store.rs",
                "crates/sqlly-services/src/dacpac/components/settings.rs",
                "crates/sqlly-services/src/security_simulator/store.rs",
                "crates/sqlly-ssrs/src/profiles.rs",
            ],
            "add what is kept there to BaseFolders::owned, then to this list"
        );
    }
}
