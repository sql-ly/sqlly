//! The export folder: plain definition files and one manifest.
//!
//! Made for version control: sorted, no timestamps, no server ids, definition
//! bytes exactly as the server gave them, and never a password.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use bytes::Bytes;
use serde::{Deserialize, Serialize};

use crate::error::{Result, SsrsError};
use crate::library::{Library, Wanted};
use crate::model::{
    CatalogItem, DataSourceBinding, DataSourceDefinition, ItemKind, ItemSettings, SharedSchedule,
    join_path, path_key,
};
use crate::paths::{FileNamer, check_item_path, resolve};
use crate::rdl;
use crate::say;
use crate::secret::Secret;

pub const MANIFEST: &str = "sqlly-reports.json";
const FORMAT: u32 = 1;
const MAX_MANIFEST_BYTES: u64 = 256 * 1024 * 1024;
const MAX_PLAIN_FILES: usize = 100_000;
/// Definitions must keep their bytes, or every one looks changed later.
const GIT_ATTRIBUTES: &str = "*.rdl -text\n*.rds -text\n*.rsd -text\n*.rsc -text\n";

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    pub format: u32,
    /// Product and version the files came from. No address: a folder often
    /// ends up in a shared repository.
    #[serde(default)]
    pub source: String,
    pub items: Vec<ManifestItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub schedules: Vec<SharedSchedule>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManifestItem {
    pub path: String,
    pub kind: ItemKind,
    /// Relative to the manifest. Folders and linked reports have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
    /// The connection string of this shared data source had a password that is
    /// not in the file.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub password_removed: bool,
    #[serde(default, skip_serializing_if = "is_empty_settings")]
    pub settings: ItemSettings,
}

fn is_empty_settings(settings: &ItemSettings) -> bool {
    *settings == ItemSettings::default()
}

/// Writes an export, or adds to one that is already there.
pub struct FolderWriter {
    root: PathBuf,
    namer: FileNamer,
    items: BTreeMap<String, ManifestItem>,
    schedules: Vec<SharedSchedule>,
    source: String,
    written: Vec<String>,
}

impl FolderWriter {
    /// The folder must be empty, new, or an earlier export.
    pub fn create(root: &Path, source: String) -> Result<Self> {
        std::fs::create_dir_all(root)?;
        let mut writer = Self {
            root: root.to_path_buf(),
            namer: FileNamer::default(),
            items: BTreeMap::new(),
            schedules: Vec::new(),
            source,
            written: Vec::new(),
        };
        writer.namer.reserve(MANIFEST);
        writer.namer.reserve(".gitattributes");
        if root.join(MANIFEST).exists() {
            let manifest = read_manifest(root)?;
            for item in manifest.items {
                if let Some(file) = &item.file {
                    writer.namer.reserve(file);
                }
                writer.items.insert(path_key(&item.path), item);
            }
            writer.schedules = manifest.schedules;
        } else {
            let other = std::fs::read_dir(root)?
                .filter_map(std::result::Result::ok)
                .any(|e| {
                    let name = e.file_name().to_string_lossy().to_lowercase();
                    // The others are made by the file managers of macOS and Windows.
                    !matches!(
                        name.as_str(),
                        ".git" | ".ds_store" | "desktop.ini" | "thumbs.db"
                    )
                });
            if other {
                return Err(SsrsError::Invalid(say!(
                    "errors.folder_not_empty",
                    "{folder} already has other files in it. Choose an empty folder or an earlier export",
                    folder = root.display().to_string()
                )));
            }
        }
        Ok(writer)
    }

    /// Writes one item, replacing the same item from an earlier export.
    pub fn add(
        &mut self,
        item: &CatalogItem,
        settings: ItemSettings,
        content: Option<&[u8]>,
    ) -> Result<()> {
        check_item_path(&item.path)?;
        let key = path_key(&item.path);
        let old = self.items.get(&key);
        let file = match content {
            None => None,
            Some(content) => {
                let file = match old {
                    Some(old) if old.kind == item.kind && old.file.is_some() => {
                        old.file.clone().unwrap_or_default()
                    }
                    _ => self.namer.file_for(&item.path, item.kind),
                };
                let target = resolve(&self.root, &file)?;
                write_atomic(&target, content)?;
                Some(file)
            }
        };
        // A different kind under the same path leaves its old file behind.
        if let Some(stale) = old.and_then(|o| o.file.clone())
            && Some(&stale) != file.as_ref()
            && let Ok(stale) = resolve(&self.root, &stale)
        {
            let _ = std::fs::remove_file(stale);
        }
        self.written.push(key.clone());
        self.items.insert(
            key,
            ManifestItem {
                path: item.path.clone(),
                kind: item.kind,
                file,
                description: item.description.clone().filter(|d| !d.is_empty()),
                hidden: item.hidden,
                password_removed: false,
                settings: without_server_ids(settings),
            },
        );
        Ok(())
    }

    /// Returns whether a password was left out of the file.
    pub fn add_data_source(
        &mut self,
        item: &CatalogItem,
        definition: &DataSourceDefinition,
        settings: ItemSettings,
    ) -> Result<bool> {
        let definition = definition.clone().without_password();
        let text = rdl::write_data_source(&definition);
        self.add(item, settings, Some(text.as_bytes()))?;
        if let Some(entry) = self.items.get_mut(&path_key(&item.path)) {
            entry.password_removed = definition.password_removed;
        }
        Ok(definition.password_removed)
    }

    pub fn set_schedules(&mut self, schedules: Vec<SharedSchedule>) {
        self.schedules = schedules
            .into_iter()
            .map(|s| SharedSchedule {
                id: String::new(),
                next_run: None,
                ..s
            })
            .collect();
        self.schedules.sort_by(|a, b| a.name.cmp(&b.name));
    }

    /// Items from an earlier export that this one did not write again.
    pub fn stale(&self) -> Vec<String> {
        self.items
            .iter()
            .filter(|(key, _)| !self.written.contains(key))
            .map(|(_, item)| item.path.clone())
            .collect()
    }

    /// Drops the items [`Self::stale`] lists, and their files. Only files the
    /// old manifest names are ever removed. Without `portal_items` the source
    /// could not name items of those kinds, so theirs stay.
    pub fn remove_stale(&mut self, portal_items: bool) -> Result<usize> {
        let mut stale = self.stale();
        stale.retain(|path| {
            portal_items
                || self
                    .items
                    .get(&path_key(path))
                    .is_some_and(|i| !i.kind.is_rest_only())
        });
        for path in &stale {
            if let Some(item) = self.items.remove(&path_key(path))
                && let Some(file) = item.file
            {
                let file = resolve(&self.root, &file)?;
                match std::fs::remove_file(&file) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                    _ => {}
                }
            }
        }
        Ok(stale.len())
    }

    /// Writes the manifest last, so an interrupted first export is not
    /// mistaken for a complete one.
    pub fn finish(self) -> Result<Manifest> {
        let mut items: Vec<ManifestItem> = self.items.into_values().collect();
        items.sort_by_key(|item| path_key(&item.path));
        let manifest = Manifest {
            format: FORMAT,
            source: self.source,
            items,
            schedules: self.schedules,
        };
        let mut text =
            serde_json::to_string_pretty(&manifest).map_err(|e| SsrsError::Io(e.to_string()))?;
        text.push('\n');
        write_atomic(&self.root.join(MANIFEST), text.as_bytes())?;
        let attributes = self.root.join(".gitattributes");
        if !attributes.exists() {
            write_atomic(&attributes, GIT_ATTRIBUTES.as_bytes())?;
        }
        Ok(manifest)
    }
}

/// Ids and run times differ on every server and would only make noise.
fn without_server_ids(mut settings: ItemSettings) -> ItemSettings {
    for subscription in settings.subscriptions.iter_mut().flatten() {
        subscription.id.clear();
        subscription.status = None;
        subscription.last_run = None;
        if subscription.shared_schedule.is_some() {
            subscription.match_data.clear();
        }
        subscription
            .delivery_settings
            .retain(|s| !crate::model::is_secret_setting(&s.name));
    }
    for source in &mut settings.data_sources {
        if let DataSourceBinding::Embedded { definition } = &mut source.binding {
            *definition = std::mem::take(definition).without_password();
        }
    }
    settings
}

/// Beside the old file first, so a full disk does not cost what is there.
pub fn write_atomic(path: &Path, content: &[u8]) -> Result<()> {
    replace(path, |temporary| std::fs::write(temporary, content))
}

/// [`write_atomic`] for a file only this user may read, and that is on the disk
/// when this returns.
pub(crate) fn write_private(path: &Path, content: &[u8]) -> Result<()> {
    replace(path, |temporary| {
        let mut file = private().create_new(true).open(temporary)?;
        file.write_all(content)?;
        file.sync_all()
    })?;
    // The new name has to be on the disk too. Windows does that by itself.
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        std::fs::File::open(parent).and_then(|folder| folder.sync_all())?;
    }
    Ok(())
}

/// On Windows the folder decides who may read a new file.
pub(crate) fn private() -> std::fs::OpenOptions {
    let mut options = std::fs::OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}

fn replace(path: &Path, write: impl FnOnce(&Path) -> std::io::Result<()>) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| SsrsError::Io("the file has no folder".into()))?;
    std::fs::create_dir_all(parent)?;
    let temporary = parent.join(format!(".sqlly-{}.tmp", uuid::Uuid::new_v4().simple()));
    let result = write(&temporary).and_then(|()| {
        let read_only = path.metadata().is_ok_and(|m| m.permissions().readonly());
        patiently(
            || std::fs::rename(&temporary, path),
            |e| !read_only && is_in_use(e),
        )
    });
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result.map_err(|e| SsrsError::Io(format!("{}: {e}", path.display())))
}

/// On Windows a file cannot be replaced while a virus scanner or a backup has
/// it open, which takes a moment and would end a run in the middle.
fn is_in_use(error: &std::io::Error) -> bool {
    const ACCESS_DENIED: i32 = 5;
    const SHARING_VIOLATION: i32 = 32;
    cfg!(windows)
        && matches!(
            error.raw_os_error(),
            Some(ACCESS_DENIED | SHARING_VIOLATION)
        )
}

/// Tries again for about half a second.
fn patiently(
    mut step: impl FnMut() -> std::io::Result<()>,
    passes: impl Fn(&std::io::Error) -> bool,
) -> std::io::Result<()> {
    for wait in [10, 20, 40, 80, 160, 240] {
        match step() {
            Err(e) if passes(&e) => std::thread::sleep(std::time::Duration::from_millis(wait)),
            done => return done,
        }
    }
    step()
}

pub fn read_manifest(root: &Path) -> Result<Manifest> {
    let path = root.join(MANIFEST);
    if std::fs::metadata(&path)?.len() > MAX_MANIFEST_BYTES {
        return Err(SsrsError::Invalid(say!(
            "errors.manifest_too_large",
            "the manifest is too large to read"
        )));
    }
    let manifest: Manifest = serde_json::from_slice(&std::fs::read(&path)?).map_err(|e| {
        SsrsError::Invalid(say!(
            "errors.manifest_unreadable",
            "{file} cannot be read: {detail}",
            file = MANIFEST,
            detail = e.to_string()
        ))
    })?;
    if manifest.format > FORMAT {
        return Err(SsrsError::Unsupported(say!(
            "errors.export_newer",
            "this export was made by a newer version of SQLly"
        )));
    }
    let mut seen = std::collections::BTreeSet::new();
    for item in &manifest.items {
        check_item_path(&item.path)?;
        if !seen.insert(path_key(&item.path)) {
            return Err(SsrsError::Invalid(say!(
                "errors.manifest_twice",
                "{file} lists {path} twice",
                file = MANIFEST,
                path = item.path.as_str()
            )));
        }
        if let Some(file) = &item.file {
            resolve(root, file)?;
        }
    }
    Ok(manifest)
}

/// Reads an export, or any folder with report files in it.
pub struct FolderLibrary {
    root: PathBuf,
    items: BTreeMap<String, ManifestItem>,
    schedules: Vec<SharedSchedule>,
    pub has_manifest: bool,
    passwords: ConnectStrings,
}

/// Whole connection strings of data sources that have a password typed into
/// them, by item path and, inside a report, data source name. They stay in
/// memory; the files never have them.
#[derive(Debug, Default)]
pub struct ConnectStrings(BTreeMap<(String, String), Secret>);

impl ConnectStrings {
    pub(crate) fn remember(&mut self, path: &str, state: &crate::state::ItemState) {
        let embedded = state.settings.data_sources.iter();
        let all = state
            .source
            .iter()
            .map(|d| ("", d))
            .chain(embedded.filter_map(|s| match &s.binding {
                DataSourceBinding::Embedded { definition } => Some((s.name.as_str(), definition)),
                _ => None,
            }));
        for (name, definition) in all.filter(|(_, d)| d.has_typed_password()) {
            self.0.insert(
                (path_key(path), name.to_lowercase()),
                Secret::new(&definition.connect_string),
            );
        }
    }

    fn restore(&self, path: &str, name: &str, definition: &mut DataSourceDefinition) {
        if let Some(whole) = self.0.get(&(path_key(path), name.to_lowercase())) {
            definition.connect_string = whole.expose().to_owned();
            definition.password_removed = false;
        }
    }
}

impl FolderLibrary {
    pub fn open(root: &Path) -> Result<Self> {
        if !root.is_dir() {
            return Err(SsrsError::NotFound {
                path: root.display().to_string(),
            });
        }
        let has_manifest = root.join(MANIFEST).exists();
        let (items, schedules) = if has_manifest {
            let manifest = read_manifest(root)?;
            (manifest.items, manifest.schedules)
        } else {
            (scan(root)?, Vec::new())
        };
        Ok(Self {
            root: root.to_path_buf(),
            items: items.into_iter().map(|i| (path_key(&i.path), i)).collect(),
            schedules,
            has_manifest,
            passwords: ConnectStrings::default(),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Gives back what the files leave out, for a copy that is made to be
    /// written to other servers.
    pub(crate) fn with_passwords(mut self, passwords: ConnectStrings) -> Self {
        self.passwords = passwords;
        self
    }

    fn entry(&self, path: &str) -> Result<&ManifestItem> {
        self.items
            .get(&path_key(path))
            .ok_or_else(|| SsrsError::NotFound { path: path.into() })
    }

    async fn read(&self, path: &str) -> Result<Bytes> {
        let entry = self.entry(path)?;
        let file = entry.file.as_deref().ok_or_else(|| {
            SsrsError::Invalid(say!("errors.no_file", "{path} has no file", path = path))
        })?;
        let file = resolve(&self.root, file)?;
        tokio::fs::read(&file)
            .await
            .map(Bytes::from)
            .map_err(|e| SsrsError::Io(format!("{}: {e}", file.display())))
    }
}

/// Folders and files as a catalog, for a designer project or loose files.
fn scan(root: &Path) -> Result<Vec<ManifestItem>> {
    let mut out: Vec<ManifestItem> = Vec::new();
    let mut taken = std::collections::BTreeSet::new();
    let mut folders = vec![(root.to_path_buf(), String::new(), "/".to_owned())];
    while let Some((folder, relative, path)) = folders.pop() {
        let mut entries: Vec<_> = std::fs::read_dir(&folder)?
            .filter_map(std::result::Result::ok)
            .collect();
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for entry in entries {
            let Some(file_name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let kind = entry.file_type()?;
            if file_name.starts_with('.') || kind.is_symlink() {
                continue;
            }
            let relative = if relative.is_empty() {
                file_name.clone()
            } else {
                format!("{relative}/{file_name}")
            };
            if kind.is_dir() {
                if matches!(
                    file_name.to_ascii_lowercase().as_str(),
                    "bin" | "obj" | "node_modules"
                ) {
                    continue;
                }
                let path = join_path(&path, &file_name);
                if taken.insert(path_key(&path)) {
                    out.push(ManifestItem {
                        path: path.clone(),
                        kind: ItemKind::Folder,
                        ..ManifestItem::default()
                    });
                }
                folders.push((entry.path(), relative, path));
                continue;
            }
            let (stem, extension) = file_name.rsplit_once('.').unwrap_or((&file_name, ""));
            let (kind, name) = match extension.to_ascii_lowercase().as_str() {
                "rdl" => (ItemKind::Report, stem),
                "rds" => (ItemKind::DataSource, stem),
                "rsd" => (ItemKind::DataSet, stem),
                "pbix" => (ItemKind::PowerBiReport, stem),
                "png" | "jpg" | "jpeg" | "gif" | "bmp" | "svg" => {
                    (ItemKind::Resource, file_name.as_str())
                }
                // Source files and documents beside the reports are not items.
                _ => continue,
            };
            let mut item_path = join_path(&path, name);
            if !taken.insert(path_key(&item_path)) {
                item_path = join_path(&path, &file_name);
                if !taken.insert(path_key(&item_path)) {
                    continue;
                }
            }
            if out.len() >= MAX_PLAIN_FILES {
                return Err(SsrsError::Invalid(say!(
                    "errors.too_many_files",
                    "the folder has too many files"
                )));
            }
            out.push(ManifestItem {
                path: item_path,
                kind,
                file: Some(relative),
                ..ManifestItem::default()
            });
        }
    }
    // Folders with no reports anywhere below them are just folders.
    let with_items: Vec<String> = out
        .iter()
        .filter(|i| i.kind != ItemKind::Folder)
        .map(|i| i.path.clone())
        .collect();
    out.retain(|i| {
        i.kind != ItemKind::Folder
            || with_items
                .iter()
                .any(|p| crate::model::is_under(p, &i.path))
    });
    Ok(out)
}

#[async_trait]
impl Library for FolderLibrary {
    fn label(&self) -> String {
        self.root.file_name().map_or_else(
            || self.root.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        )
    }

    async fn list(&self) -> Result<Vec<CatalogItem>> {
        Ok(self
            .items
            .values()
            .map(|item| CatalogItem {
                description: item.description.clone(),
                hidden: item.hidden,
                ..CatalogItem::new(item.path.clone(), item.kind)
            })
            .collect())
    }

    async fn definition(&self, item: &CatalogItem) -> Result<Bytes> {
        self.read(&item.path).await
    }

    async fn data_source(&self, path: &str) -> Result<DataSourceDefinition> {
        let mut definition = rdl::parse_data_source(&self.read(path).await?)?;
        definition.password_removed = self.entry(path)?.password_removed;
        self.passwords.restore(path, "", &mut definition);
        Ok(definition)
    }

    async fn settings(&self, item: &CatalogItem, wanted: Wanted) -> Result<ItemSettings> {
        let mut settings = self.entry(&item.path)?.settings.clone();
        for source in &mut settings.data_sources {
            if let DataSourceBinding::Embedded { definition } = &mut source.binding {
                self.passwords.restore(&item.path, &source.name, definition);
            }
        }
        if !wanted.security {
            settings.policies = None;
        }
        if !wanted.subscriptions {
            settings.subscriptions = None;
        }
        Ok(settings)
    }

    async fn schedules(&self) -> Result<Vec<SharedSchedule>> {
        Ok(self.schedules.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_in_use_is_tried_again_for_a_while() {
        let busy = || Err(std::io::Error::other("busy"));
        let mut tries = 0;
        let done = patiently(
            || {
                tries += 1;
                if tries < 3 { busy() } else { Ok(()) }
            },
            |_| true,
        );
        assert!(done.is_ok() && tries == 3);

        let mut tries = 0;
        let refused = patiently(
            || {
                tries += 1;
                busy()
            },
            |_| false,
        );
        assert!(refused.is_err() && tries == 1);
        assert!(patiently(busy, |_| true).is_err(), "it ends");
    }

    #[cfg(windows)]
    #[test]
    fn a_file_a_scanner_has_open_is_replaced_when_it_lets_go() {
        use std::os::windows::fs::OpenOptionsExt as _;
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("run.json");
        std::fs::write(&file, "old").unwrap();
        let open = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&file)
            .unwrap();
        let scanner = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            drop(open);
        });
        write_private(&file, b"new").unwrap();
        scanner.join().unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"new");
    }

    #[test]
    fn files_of_a_file_manager_do_not_fill_a_folder() {
        let folder = tempfile::tempdir().unwrap();
        for name in [".DS_Store", "desktop.ini", "Thumbs.db"] {
            std::fs::write(folder.path().join(name), "").unwrap();
        }
        assert!(FolderWriter::create(folder.path(), String::new()).is_ok());
        std::fs::write(folder.path().join("notes.txt"), "").unwrap();
        assert!(FolderWriter::create(folder.path(), String::new()).is_err());
    }
    use crate::model::CredentialRetrieval;

    fn item(path: &str, kind: ItemKind) -> CatalogItem {
        CatalogItem::new(path, kind)
    }

    #[tokio::test]
    async fn round_trip_keeps_bytes_and_drops_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = FolderWriter::create(dir.path(), "SSRS 15".into()).unwrap();
        writer
            .add(
                &item("/Sales", ItemKind::Folder),
                ItemSettings::default(),
                None,
            )
            .unwrap();
        writer
            .add(
                &item("/Sales/Daily", ItemKind::Report),
                ItemSettings::default(),
                Some(b"<Report/>\r\n"),
            )
            .unwrap();
        let removed = writer
            .add_data_source(
                &item("/Sales/Db", ItemKind::DataSource),
                &DataSourceDefinition {
                    connect_string: "Data Source=x;Password=hunter2".into(),
                    credentials: CredentialRetrieval::Store,
                    user_name: Some("svc".into()),
                    ..DataSourceDefinition::default()
                },
                ItemSettings::default(),
            )
            .unwrap();
        assert!(removed);
        writer.finish().unwrap();

        for file in [MANIFEST, "Sales/Db.rds"] {
            let text = std::fs::read_to_string(dir.path().join(file)).unwrap();
            assert!(!text.contains("hunter2"), "{file}");
        }
        let library = FolderLibrary::open(dir.path()).unwrap();
        assert!(library.has_manifest);
        let items = library.list().await.unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(
            &library
                .definition(&item("/sales/daily", ItemKind::Report))
                .await
                .unwrap()[..],
            b"<Report/>\r\n"
        );
        let source = library.data_source("/Sales/Db").await.unwrap();
        assert_eq!(source.user_name.as_deref(), Some("svc"));
    }

    #[test]
    fn exporting_again_reuses_files_and_can_remove_what_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = FolderWriter::create(dir.path(), "a".into()).unwrap();
        for path in ["/A", "/B"] {
            writer
                .add(
                    &item(path, ItemKind::Report),
                    ItemSettings::default(),
                    Some(b"1"),
                )
                .unwrap();
        }
        writer.finish().unwrap();
        let before = std::fs::read(dir.path().join(MANIFEST)).unwrap();

        let mut writer = FolderWriter::create(dir.path(), "a".into()).unwrap();
        for path in ["/A", "/B"] {
            writer
                .add(
                    &item(path, ItemKind::Report),
                    ItemSettings::default(),
                    Some(b"1"),
                )
                .unwrap();
        }
        writer.finish().unwrap();
        assert_eq!(
            before,
            std::fs::read(dir.path().join(MANIFEST)).unwrap(),
            "no noise for git"
        );

        let mut writer = FolderWriter::create(dir.path(), "a".into()).unwrap();
        writer
            .add(
                &item("/A", ItemKind::Report),
                ItemSettings::default(),
                Some(b"2"),
            )
            .unwrap();
        assert_eq!(writer.stale(), ["/B"]);
        assert_eq!(writer.remove_stale(true).unwrap(), 1);
        writer.finish().unwrap();
        assert!(!dir.path().join("B.rdl").exists());
        assert_eq!(std::fs::read(dir.path().join("A.rdl")).unwrap(), b"2");
    }

    #[test]
    fn refuses_a_folder_with_other_files_and_a_hostile_manifest() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes.txt"), "x").unwrap();
        assert!(FolderWriter::create(dir.path(), String::new()).is_err());

        for bad in [
            r#"{"format":1,"items":[{"path":"/A","kind":"report","file":"../../x"}]}"#,
            r#"{"format":1,"items":[{"path":"/../A","kind":"report"}]}"#,
            r#"{"format":1,"items":[{"path":"/A","kind":"report"},{"path":"/a","kind":"report"}]}"#,
            r#"{"format":99,"items":[]}"#,
            "nope",
        ] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join(MANIFEST), bad).unwrap();
            assert!(FolderLibrary::open(dir.path()).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn plain_folders_work_without_a_manifest() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("Sales/bin")).unwrap();
        std::fs::create_dir_all(dir.path().join("empty")).unwrap();
        std::fs::write(dir.path().join("Sales/Daily.rdl"), "<Report/>").unwrap();
        std::fs::write(dir.path().join("Sales/bin/Daily.rdl"), "<Report/>").unwrap();
        std::fs::write(dir.path().join("Shared.rds"), "<x/>").unwrap();
        std::fs::write(dir.path().join("Project.rptproj"), "<x/>").unwrap();
        let library = FolderLibrary::open(dir.path()).unwrap();
        let paths: Vec<_> = library
            .list()
            .await
            .unwrap()
            .into_iter()
            .map(|i| i.path)
            .collect();
        assert_eq!(
            paths,
            ["/sales", "/sales/daily", "/shared"].map(|p| {
                // Listed in key order, spelled as on disk.
                match p {
                    "/sales" => "/Sales",
                    "/sales/daily" => "/Sales/Daily",
                    _ => "/Shared",
                }
            })
        );
    }
}
