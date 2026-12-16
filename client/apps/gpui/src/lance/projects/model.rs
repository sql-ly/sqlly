//! Pure state for the Projects section: the opened project, the local
//! bindings the user typed (never written into the project), how missing
//! dependencies read, and the bounded file walk the artifact scan needs.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use sqlly_retrieval::{
    ArtifactScanReport, DatasetAvailability, MissingDependency, PROJECT_MANIFEST_FILE,
    ParameterKind, ProjectBindings, ProjectManifest, ScanFindingKind,
};

/// Creates the project folder `dir` (if needed) and writes an empty, valid
/// manifest into it, named after the folder. Returns the manifest path, or
/// an error key and its `{detail}`. An existing project file is never
/// overwritten: the caller opens it instead.
pub(crate) fn create_empty_project(dir: &Path) -> Result<PathBuf, (&'static str, String)> {
    let name = dir
        .file_name()
        .map(|name| name.to_string_lossy().trim().to_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "retrieval-project".to_owned());
    let id: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let id = if id.is_empty() {
        "retrieval-project".to_owned()
    } else {
        id
    };
    let json = ProjectManifest::new(sqlly_retrieval::ProjectId::new(id), name)
        .to_canonical_json()
        .map_err(|error| ("lance.projects.create_failed", error.to_string()))?;
    let failed = |error: std::io::Error, path: &Path| {
        (
            "lance.projects.create_failed",
            format!("{}: {error}", path.display()),
        )
    };
    std::fs::create_dir_all(dir).map_err(|error| failed(error, dir))?;
    let path = dir.join(PROJECT_MANIFEST_FILE);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                ("lance.projects.create_exists", dir.display().to_string())
            } else {
                failed(error, &path)
            }
        })?;
    std::io::Write::write_all(&mut file, json.as_bytes()).map_err(|error| failed(error, &path))?;
    Ok(path)
}

/// Why the project file at `path` could not be read, as an error key and
/// its `{detail}`. A folder without a project file says so in plain words
/// (naming the folder) instead of ending in the OS's "(os error 2)".
pub(crate) fn manifest_read_failure(path: &Path, error: &std::io::Error) -> (&'static str, String) {
    if error.kind() == std::io::ErrorKind::NotFound {
        let folder = path.parent().unwrap_or(path);
        return (
            "lance.projects.manifest_missing",
            folder.display().to_string(),
        );
    }
    let message = error.to_string();
    // Rust appends the raw errno ("Permission denied (os error 13)"); the
    // words before it are the part a person can act on.
    let message = match message.rfind(" (os error ") {
        Some(at) if message.ends_with(')') => &message[..at],
        _ => message.as_str(),
    };
    (
        "lance.projects.manifest_unreadable",
        format!("{}: {message}", path.display()),
    )
}

/// Bounds for reading a project directory into memory for the scan.
pub(crate) const MAX_PROJECT_FILES: usize = 2_000;
pub(crate) const MAX_PROJECT_BYTES: u64 = 64 * 1024 * 1024;

/// Which size bound stopped a project directory scan or export.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProjectScanLimit {
    TooManyFiles { max_files: usize },
    TooManyBytes { max_bytes: u64 },
}

/// Failure while walking or exporting a project's files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProjectScanError {
    Limit(ProjectScanLimit),
    Detail(String),
}

#[derive(Debug, Clone)]
pub(crate) struct OpenedProject {
    pub dir: PathBuf,
    pub manifest: ProjectManifest,
    pub scan: ArtifactScanReport,
}

/// Values for this machine only. Connection parameters hold a local
/// connection ID; text parameters override the environment's defaults.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct BindingDraft {
    pub environment: Option<String>,
    pub values: BTreeMap<String, String>,
}

impl BindingDraft {
    /// Blank values are left out so the backend reports them as unbound
    /// instead of binding an empty string.
    pub fn bindings(&self) -> ProjectBindings {
        ProjectBindings {
            environment: self.environment.clone(),
            values: self
                .values
                .iter()
                .filter(|(_, value)| !value.trim().is_empty())
                .map(|(name, value)| (name.clone(), value.trim().to_owned()))
                .collect(),
        }
    }

    /// Drops values for parameters the newly opened manifest does not
    /// declare, and an environment it does not name.
    pub fn retain_for(&mut self, manifest: &ProjectManifest) {
        self.values
            .retain(|name, _| manifest.parameters.contains_key(name));
        if self
            .environment
            .as_ref()
            .is_some_and(|environment| !manifest.environments.contains_key(environment))
        {
            self.environment = None;
        }
    }
}

pub(crate) fn parameters_of(manifest: &ProjectManifest, kind: ParameterKind) -> Vec<String> {
    manifest
        .parameters
        .iter()
        .filter(|(_, parameter)| parameter.kind == kind)
        .map(|(name, _)| name.clone())
        .collect()
}

/// One dataset the resolver must look up: the local connection value, the
/// table after `${param}` substitution, and the manifest alias. Mirrors the
/// binding order of `open_project` (environment defaults, then typed values).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BoundTarget {
    pub alias: String,
    pub connection: String,
    pub table: String,
}

pub(crate) fn bound_targets(
    manifest: &ProjectManifest,
    bindings: &ProjectBindings,
) -> Vec<BoundTarget> {
    let mut values: BTreeMap<&str, &str> = BTreeMap::new();
    if let Some(defaults) = bindings
        .environment
        .as_ref()
        .and_then(|environment| manifest.environments.get(environment))
    {
        values.extend(defaults.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    }
    for (name, value) in &bindings.values {
        if manifest.parameters.contains_key(name) {
            values.insert(name, value);
        }
    }
    manifest
        .datasets
        .iter()
        .filter_map(|(alias, dataset)| {
            let connection = values.get(dataset.connection.as_str())?;
            let table = match dataset
                .table
                .strip_prefix("${")
                .and_then(|rest| rest.strip_suffix('}'))
            {
                Some(parameter) => (*values.get(parameter)?).to_owned(),
                None => dataset.table.clone(),
            };
            Some(BoundTarget {
                alias: alias.clone(),
                connection: (*connection).to_owned(),
                table,
            })
        })
        .collect()
}

/// How a pinned dataset answers once its versions (and tags, when the
/// dataset has them) are known. The head version is reported for context
/// only; a missing pin is never satisfied by it.
pub(crate) fn pin_availability(
    pin: &sqlly_retrieval::DatasetSelector,
    versions: &[u64],
    head: u64,
    tags: Option<&[(String, u64)]>,
) -> DatasetAvailability {
    match pin {
        sqlly_retrieval::DatasetSelector::Version(version) => {
            if versions.contains(version) {
                DatasetAvailability::Available {
                    version: *version,
                    schema_fingerprint: None,
                }
            } else {
                DatasetAvailability::PinnedVersionMissing {
                    head_version: Some(head),
                }
            }
        }
        sqlly_retrieval::DatasetSelector::Tag(tag) => match tags {
            None => DatasetAvailability::Unknown {
                reason: ProbeReason::TagsUnavailable.encode(),
            },
            Some(tags) => tags.iter().find(|(name, _)| name == tag).map_or(
                DatasetAvailability::TagMissing,
                |(_, version)| DatasetAvailability::Available {
                    version: *version,
                    schema_fingerprint: None,
                },
            ),
        },
        sqlly_retrieval::DatasetSelector::Head => DatasetAvailability::Unknown {
            reason: ProbeReason::PinNeeded.encode(),
        },
    }
}

/// A missing dependency as the grid shows it: catalog key for the kind, the
/// subject (alias or parameter) and a detail built from typed data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MissingRow {
    pub key: &'static str,
    pub subject: String,
    pub detail: MissingDetail,
}

/// Why the app could not check a pinned dataset. The backend's
/// availability carries a free-text reason, so the app's own reasons travel
/// in it as a stable code ([`ProbeReason::encode`]) and are worded from the
/// catalog when the grid shows them, never stored as translated text.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "probe", rename_all = "snake_case")]
pub(crate) enum ProbeReason {
    NotChecked,
    NoSavedConnection { connection: String },
    NotLance { name: String },
    BranchMissing { branch: String },
    PinNeeded,
    TagsUnavailable,
}

const PROBE_REASON_PREFIX: &str = "sqlly-probe:";

impl ProbeReason {
    pub(crate) fn encode(&self) -> String {
        format!(
            "{PROBE_REASON_PREFIX}{}",
            serde_json::to_string(self).unwrap_or_default()
        )
    }

    pub(crate) fn decode(reason: &str) -> Option<Self> {
        serde_json::from_str(reason.strip_prefix(PROBE_REASON_PREFIX)?).ok()
    }
}

/// A backend reason as a grid detail: the app's own coded reasons become
/// typed, anything else (an adapter error) stays as text.
fn reason_detail(reason: &str) -> MissingDetail {
    ProbeReason::decode(reason).map_or_else(
        || MissingDetail::Reason(reason.to_owned()),
        MissingDetail::Probe,
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MissingDetail {
    None,
    Reason(String),
    Probe(ProbeReason),
    HeadVersion(Option<u64>),
    Fingerprint {
        expected: String,
        actual: Option<String>,
    },
}

pub(crate) fn missing_row(missing: &MissingDependency) -> MissingRow {
    match missing {
        MissingDependency::UnknownEnvironment { environment } => MissingRow {
            key: "lance.projects.missing_environment",
            subject: environment.clone(),
            detail: MissingDetail::None,
        },
        MissingDependency::UnboundParameter { parameter } => MissingRow {
            key: "lance.projects.missing_parameter",
            subject: parameter.clone(),
            detail: MissingDetail::None,
        },
        MissingDependency::UndeclaredBinding { parameter } => MissingRow {
            key: "lance.projects.missing_undeclared",
            subject: parameter.clone(),
            detail: MissingDetail::None,
        },
        MissingDependency::SchemaChanged {
            alias,
            expected,
            actual,
        } => MissingRow {
            key: "lance.projects.missing_schema",
            subject: alias.clone(),
            detail: MissingDetail::Fingerprint {
                expected: expected.clone(),
                actual: actual.clone(),
            },
        },
        MissingDependency::Dataset {
            alias,
            availability,
        } => {
            let (key, detail) = match availability {
                DatasetAvailability::ConnectionUnavailable { reason } => {
                    ("lance.projects.missing_connection", reason_detail(reason))
                }
                DatasetAvailability::TableMissing => {
                    ("lance.projects.missing_table", MissingDetail::None)
                }
                DatasetAvailability::PinnedVersionMissing { head_version } => (
                    "lance.projects.missing_version",
                    MissingDetail::HeadVersion(*head_version),
                ),
                DatasetAvailability::TagMissing => {
                    ("lance.projects.missing_tag", MissingDetail::None)
                }
                DatasetAvailability::Unknown { reason } => {
                    ("lance.projects.missing_unknown", reason_detail(reason))
                }
                // `open_project` never reports an available dataset as
                // missing; keep a readable row if a future backend does.
                DatasetAvailability::Available { .. } => {
                    ("lance.projects.missing_unknown", MissingDetail::None)
                }
            };
            MissingRow {
                key,
                subject: alias.clone(),
                detail,
            }
        }
    }
}

/// The catalog key naming a missing dependency's kind.
pub(crate) fn missing_kind_key(missing: &MissingDependency) -> &'static str {
    match missing {
        MissingDependency::UnknownEnvironment { .. } => "lance.projects.missing_environment",
        MissingDependency::UnboundParameter { .. } => "lance.projects.missing_parameter",
        MissingDependency::UndeclaredBinding { .. } => "lance.projects.missing_undeclared",
        MissingDependency::SchemaChanged { .. } => "lance.projects.missing_schema",
        MissingDependency::Dataset { availability, .. } => match availability {
            DatasetAvailability::ConnectionUnavailable { .. } => {
                "lance.projects.missing_connection"
            }
            DatasetAvailability::TableMissing => "lance.projects.missing_table",
            DatasetAvailability::PinnedVersionMissing { .. } => "lance.projects.missing_version",
            DatasetAvailability::TagMissing => "lance.projects.missing_tag",
            DatasetAvailability::Unknown { .. } | DatasetAvailability::Available { .. } => {
                "lance.projects.missing_unknown"
            }
        },
    }
}

pub(crate) fn scan_kind_key(kind: ScanFindingKind) -> &'static str {
    match kind {
        ScanFindingKind::UndeclaredFile => "lance.projects.scan_undeclared",
        ScanFindingKind::MissingBundleFile => "lance.projects.scan_missing_bundle",
        ScanFindingKind::ChecksumMismatch => "lance.projects.scan_checksum",
        ScanFindingKind::PossibleSecret => "lance.projects.scan_secret",
        ScanFindingKind::LocalPath => "lance.projects.scan_local_path",
        ScanFindingKind::InvalidManifest => "lance.projects.scan_invalid_manifest",
    }
}

/// Every regular file under `dir` as (relative forward-slash path, bytes),
/// skipping `.git`. Fails instead of truncating when the bounds are hit, so
/// the scan never passes a directory it did not fully read.
pub(crate) fn collect_project_files(
    dir: &Path,
) -> Result<Vec<(String, Vec<u8>)>, ProjectScanError> {
    collect_project_files_with_limits(dir, MAX_PROJECT_FILES, MAX_PROJECT_BYTES)
}

fn collect_project_files_with_limits(
    dir: &Path,
    max_files: usize,
    max_bytes: u64,
) -> Result<Vec<(String, Vec<u8>)>, ProjectScanError> {
    let cancel = sqlly_lance::CancellationToken::new();
    let mut files = Vec::new();
    let mut total = 0u64;
    let mut pending = vec![dir.to_path_buf()];
    while let Some(current) = pending.pop() {
        let entries = std::fs::read_dir(&current)
            .map_err(|error| ProjectScanError::Detail(format!("{}: {error}", current.display())))?;
        for entry in entries {
            let entry = entry.map_err(|error| {
                ProjectScanError::Detail(format!("{}: {error}", current.display()))
            })?;
            let path = entry.path();
            let file_type = entry.file_type().map_err(|error| {
                ProjectScanError::Detail(format!("{}: {error}", path.display()))
            })?;
            if file_type.is_dir() {
                if entry.file_name() != ".git" {
                    pending.push(path);
                }
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            if files.len() == max_files {
                return Err(ProjectScanError::Limit(ProjectScanLimit::TooManyFiles {
                    max_files,
                }));
            }
            let remaining = max_bytes.saturating_sub(total);
            let bytes = match crate::lance::op_host::read_bounded_bytes(&path, remaining, &cancel) {
                Ok(bytes) => bytes,
                Err(crate::lance::op_host::BoundedReadError::TooLarge { .. }) => {
                    return Err(ProjectScanError::Limit(ProjectScanLimit::TooManyBytes {
                        max_bytes,
                    }));
                }
                Err(error) => {
                    return Err(ProjectScanError::Detail(format!(
                        "{}: {error}",
                        path.display()
                    )));
                }
            };
            total = total.saturating_add(bytes.len() as u64);
            let relative = path
                .strip_prefix(dir)
                .map_err(|error| ProjectScanError::Detail(error.to_string()))?
                .components()
                .map(|part| part.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            files.push((relative, bytes));
        }
    }
    files.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(files)
}

/// What an export writes: the canonical manifest plus every declared bundle
/// file read from the source project. Nothing undeclared is copied. Enforces
/// the same file count and byte limits as [`collect_project_files`].
pub(crate) fn export_file_set(
    manifest: &ProjectManifest,
    source_dir: &Path,
) -> Result<Vec<(String, Vec<u8>)>, ProjectScanError> {
    export_file_set_with_limits(manifest, source_dir, MAX_PROJECT_FILES, MAX_PROJECT_BYTES)
}

fn export_file_set_with_limits(
    manifest: &ProjectManifest,
    source_dir: &Path,
    max_files: usize,
    max_bytes: u64,
) -> Result<Vec<(String, Vec<u8>)>, ProjectScanError> {
    let cancel = sqlly_lance::CancellationToken::new();
    let json = manifest
        .to_canonical_json()
        .map_err(|error| ProjectScanError::Detail(error.to_string()))?;
    let manifest_bytes = json.into_bytes();
    if max_files == 0 {
        return Err(ProjectScanError::Limit(ProjectScanLimit::TooManyFiles {
            max_files,
        }));
    }
    let mut total = manifest_bytes.len() as u64;
    if total > max_bytes {
        return Err(ProjectScanError::Limit(ProjectScanLimit::TooManyBytes {
            max_bytes,
        }));
    }
    let mut files = vec![(PROJECT_MANIFEST_FILE.to_owned(), manifest_bytes)];
    for file in manifest
        .sample_bundle
        .iter()
        .flat_map(|bundle| &bundle.files)
    {
        if files.len() == max_files {
            return Err(ProjectScanError::Limit(ProjectScanLimit::TooManyFiles {
                max_files,
            }));
        }
        let path = source_dir.join(&file.path);
        let remaining = max_bytes.saturating_sub(total);
        let bytes = match crate::lance::op_host::read_bounded_bytes(&path, remaining, &cancel) {
            Ok(bytes) => bytes,
            Err(crate::lance::op_host::BoundedReadError::TooLarge { .. }) => {
                return Err(ProjectScanError::Limit(ProjectScanLimit::TooManyBytes {
                    max_bytes,
                }));
            }
            Err(error) => {
                return Err(ProjectScanError::Detail(format!(
                    "{}: {error}",
                    path.display()
                )));
            }
        };
        total = total.saturating_add(bytes.len() as u64);
        files.push((file.path.clone(), bytes));
    }
    Ok(files)
}

/// Writes the canonical manifest and streams every declared bundle file from
/// `source_dir` into `target_dir` via [`std::fs::copy`] without buffering all
/// bundle bytes in memory. Returns `Ok(false)` if cancelled.
pub(crate) fn export_project_files(
    manifest: &ProjectManifest,
    source_dir: &Path,
    target_dir: &Path,
    cancellation: &sqlly_lance::CancellationToken,
) -> Result<bool, ProjectScanError> {
    export_project_files_with_limits(
        manifest,
        source_dir,
        target_dir,
        MAX_PROJECT_FILES,
        MAX_PROJECT_BYTES,
        cancellation,
    )
}

fn export_project_files_with_limits(
    manifest: &ProjectManifest,
    source_dir: &Path,
    target_dir: &Path,
    max_files: usize,
    max_bytes: u64,
    cancellation: &sqlly_lance::CancellationToken,
) -> Result<bool, ProjectScanError> {
    if cancellation.is_cancelled() {
        return Ok(false);
    }
    let json = manifest
        .to_canonical_json()
        .map_err(|error| ProjectScanError::Detail(error.to_string()))?;
    let manifest_bytes = json.as_bytes();
    let bundle_files: Vec<&str> = manifest
        .sample_bundle
        .iter()
        .flat_map(|bundle| &bundle.files)
        .map(|file| file.path.as_str())
        .collect();
    if 1usize.saturating_add(bundle_files.len()) > max_files {
        return Err(ProjectScanError::Limit(ProjectScanLimit::TooManyFiles {
            max_files,
        }));
    }
    let mut planned_bytes = manifest_bytes.len() as u64;
    if planned_bytes > max_bytes {
        return Err(ProjectScanError::Limit(ProjectScanLimit::TooManyBytes {
            max_bytes,
        }));
    }
    for relative in &bundle_files {
        if cancellation.is_cancelled() {
            return Ok(false);
        }
        let src = source_dir.join(relative);
        let meta = std::fs::metadata(&src)
            .map_err(|error| ProjectScanError::Detail(format!("{}: {error}", src.display())))?;
        planned_bytes = planned_bytes.saturating_add(meta.len());
        if planned_bytes > max_bytes {
            return Err(ProjectScanError::Limit(ProjectScanLimit::TooManyBytes {
                max_bytes,
            }));
        }
    }
    if cancellation.is_cancelled() {
        return Ok(false);
    }
    std::fs::create_dir_all(target_dir)
        .map_err(|error| ProjectScanError::Detail(format!("{}: {error}", target_dir.display())))?;
    let manifest_path = target_dir.join(PROJECT_MANIFEST_FILE);
    std::fs::write(&manifest_path, manifest_bytes).map_err(|error| {
        ProjectScanError::Detail(format!("{}: {error}", manifest_path.display()))
    })?;
    let mut copied_bytes = manifest_bytes.len() as u64;
    for relative in bundle_files {
        if cancellation.is_cancelled() {
            return Ok(false);
        }
        let src = source_dir.join(relative);
        let dst = target_dir.join(relative);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                ProjectScanError::Detail(format!("{}: {error}", parent.display()))
            })?;
        }
        let copied = std::fs::copy(&src, &dst)
            .map_err(|error| ProjectScanError::Detail(format!("{}: {error}", dst.display())))?;
        copied_bytes = copied_bytes.saturating_add(copied);
        if copied_bytes > max_bytes {
            let _ = std::fs::remove_file(&dst);
            return Err(ProjectScanError::Limit(ProjectScanLimit::TooManyBytes {
                max_bytes,
            }));
        }
    }
    Ok(true)
}

/// The panel's opening sentence: whether the open project can run here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProjectVerdict {
    NoProject,
    /// Open, datasets not yet checked against the chosen bindings.
    NotChecked {
        datasets: usize,
    },
    Ready {
        bound: usize,
    },
    NotReady {
        missing: usize,
    },
}

/// `datasets` is `None` with no project open; `report` is (bound, missing)
/// of the last binding check.
pub(crate) fn project_verdict(
    datasets: Option<usize>,
    report: Option<(usize, usize)>,
) -> ProjectVerdict {
    match (datasets, report) {
        (None, _) => ProjectVerdict::NoProject,
        (Some(datasets), None) => ProjectVerdict::NotChecked { datasets },
        (Some(_), Some((bound, 0))) => ProjectVerdict::Ready { bound },
        (Some(_), Some((_, missing))) => ProjectVerdict::NotReady { missing },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_project_is_an_empty_valid_manifest_named_after_its_folder() {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("Support Search");
        let path = create_empty_project(&dir).expect("created");
        assert_eq!(path, dir.join(PROJECT_MANIFEST_FILE));
        let json = std::fs::read_to_string(&path).expect("written");
        let manifest = ProjectManifest::from_json(&json).expect("a valid manifest");
        assert_eq!(manifest.name, "Support Search");
        assert_eq!(manifest.project_id.as_str(), "support-search");
        assert!(manifest.parameters.is_empty() && manifest.datasets.is_empty());
        // Canonical, so the first save does not show a diff.
        assert_eq!(manifest.to_canonical_json().expect("canonical"), json);
    }

    #[test]
    fn a_new_project_never_overwrites_an_existing_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(PROJECT_MANIFEST_FILE);
        std::fs::write(&path, "keep me").expect("seed");
        let (key, detail) = create_empty_project(dir.path()).expect_err("exists");
        assert_eq!(key, "lance.projects.create_exists");
        assert_eq!(detail, dir.path().display().to_string());
        assert_eq!(std::fs::read_to_string(&path).expect("kept"), "keep me");
    }

    #[test]
    fn a_folder_without_a_project_file_says_so_without_the_os_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(PROJECT_MANIFEST_FILE);
        let error = std::fs::read_to_string(&path).expect_err("no manifest");
        let (key, detail) = manifest_read_failure(&path, &error);
        assert_eq!(key, "lance.projects.manifest_missing");
        assert_eq!(detail, dir.path().display().to_string());
        assert!(!detail.contains("os error"), "{detail}");

        let denied = std::io::Error::from_raw_os_error(13);
        assert!(denied.to_string().contains("os error"));
        let (key, detail) = manifest_read_failure(&path, &denied);
        assert_eq!(key, "lance.projects.manifest_unreadable");
        assert!(detail.starts_with(&path.display().to_string()), "{detail}");
        assert!(!detail.contains("os error"), "{detail}");
    }
    use sqlly_retrieval::{
        DatasetId, DatasetSelector, ProjectDataset, ProjectId, ProjectParameter,
        scan_project_artifacts,
    };

    fn manifest() -> ProjectManifest {
        let mut manifest = ProjectManifest::new(ProjectId::from("support"), "Support search");
        manifest.parameters.insert(
            "lake".into(),
            ProjectParameter {
                description: "Lance folder".into(),
                kind: ParameterKind::Connection,
            },
        );
        manifest.parameters.insert(
            "table".into(),
            ProjectParameter {
                description: "Chunk table".into(),
                kind: ParameterKind::Text,
            },
        );
        manifest.environments.insert(
            "staging".into(),
            BTreeMap::from([("table".to_owned(), "chunks_staging".to_owned())]),
        );
        manifest.datasets.insert(
            "chunks".into(),
            ProjectDataset {
                dataset_id: DatasetId::from("support-chunks"),
                connection: "lake".into(),
                table: "${table}".into(),
                namespace: None,
                branch: None,
                pin: DatasetSelector::Version(4),
                schema_fingerprint: None,
                format_version: None,
            },
        );
        manifest.validate().expect("valid manifest");
        manifest
    }

    #[test]
    fn bindings_drop_blank_values() {
        let mut draft = BindingDraft::default();
        draft.values.insert("lake".into(), "  ".into());
        draft.values.insert("table".into(), " chunks ".into());
        let bindings = draft.bindings();
        assert_eq!(bindings.values.len(), 1);
        assert_eq!(bindings.values["table"], "chunks");
    }

    #[test]
    fn bound_targets_follow_environment_then_typed_values() {
        let manifest = manifest();
        let mut draft = BindingDraft {
            environment: Some("staging".into()),
            ..BindingDraft::default()
        };
        assert!(bound_targets(&manifest, &draft.bindings()).is_empty());
        draft.values.insert("lake".into(), "conn-1".into());
        let targets = bound_targets(&manifest, &draft.bindings());
        assert_eq!(
            targets,
            vec![BoundTarget {
                alias: "chunks".into(),
                connection: "conn-1".into(),
                table: "chunks_staging".into(),
            }]
        );
        draft.values.insert("table".into(), "chunks_prod".into());
        assert_eq!(
            bound_targets(&manifest, &draft.bindings())[0].table,
            "chunks_prod"
        );
    }

    #[test]
    fn retain_for_drops_unknown_values_and_environments() {
        let mut draft = BindingDraft {
            environment: Some("gone".into()),
            values: BTreeMap::from([("old".to_owned(), "x".to_owned())]),
        };
        draft.retain_for(&manifest());
        assert_eq!(draft, BindingDraft::default());
    }

    #[test]
    fn a_missing_pin_is_never_answered_with_head() {
        let pin = DatasetSelector::Version(4);
        assert_eq!(
            pin_availability(&pin, &[5, 6], 6, None),
            DatasetAvailability::PinnedVersionMissing {
                head_version: Some(6)
            }
        );
        assert!(matches!(
            pin_availability(&pin, &[3, 4, 5], 5, None),
            DatasetAvailability::Available { version: 4, .. }
        ));
        let tag = DatasetSelector::Tag("golden".into());
        assert_eq!(
            pin_availability(&tag, &[], 1, Some(&[])),
            DatasetAvailability::TagMissing
        );
        assert!(matches!(
            pin_availability(&tag, &[], 1, Some(&[("golden".into(), 2)])),
            DatasetAvailability::Available { version: 2, .. }
        ));
        assert!(matches!(
            pin_availability(&tag, &[], 1, None),
            DatasetAvailability::Unknown { .. }
        ));
    }

    #[test]
    fn missing_rows_carry_typed_details() {
        let row = missing_row(&MissingDependency::Dataset {
            alias: "chunks".into(),
            availability: DatasetAvailability::PinnedVersionMissing {
                head_version: Some(9),
            },
        });
        assert_eq!(row.key, "lance.projects.missing_version");
        assert_eq!(row.detail, MissingDetail::HeadVersion(Some(9)));
        let row = missing_row(&MissingDependency::Dataset {
            alias: "chunks".into(),
            availability: DatasetAvailability::ConnectionUnavailable {
                reason: ProbeReason::NotLance {
                    name: "pg: \"main\"".into(),
                }
                .encode(),
            },
        });
        assert_eq!(
            row.detail,
            MissingDetail::Probe(ProbeReason::NotLance {
                name: "pg: \"main\"".into()
            })
        );
        let row = missing_row(&MissingDependency::Dataset {
            alias: "chunks".into(),
            availability: DatasetAvailability::Unknown {
                reason: "adapter said no".into(),
            },
        });
        assert_eq!(row.detail, MissingDetail::Reason("adapter said no".into()));
        let row = missing_row(&MissingDependency::UnboundParameter {
            parameter: "lake".into(),
        });
        assert_eq!(row.key, "lance.projects.missing_parameter");
        assert_eq!(
            missing_kind_key(&MissingDependency::UnboundParameter {
                parameter: "lake".into(),
            }),
            row.key
        );
    }

    #[test]
    fn collected_files_scan_clean_and_flag_undeclared_ones() {
        let dir = tempfile::tempdir().expect("temp dir");
        let manifest = manifest();
        let files = export_file_set(&manifest, dir.path()).expect("export set");
        assert!(scan_project_artifacts(&files).passed());
        for (path, bytes) in &files {
            std::fs::write(dir.path().join(path), bytes).unwrap();
        }
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join(".git/config"), b"ignored").unwrap();
        std::fs::create_dir(dir.path().join("notes")).unwrap();
        std::fs::write(dir.path().join("notes/extra.txt"), b"hello").unwrap();
        let collected = collect_project_files(dir.path()).expect("collect");
        let paths: Vec<_> = collected.iter().map(|(path, _)| path.as_str()).collect();
        assert_eq!(paths, vec!["notes/extra.txt", PROJECT_MANIFEST_FILE]);
        let report = scan_project_artifacts(&collected);
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].kind, ScanFindingKind::UndeclaredFile);
        assert_eq!(
            scan_kind_key(report.findings[0].kind),
            "lance.projects.scan_undeclared"
        );
    }

    #[test]
    fn the_verdict_says_whether_the_project_can_run_here() {
        assert_eq!(project_verdict(None, None), ProjectVerdict::NoProject);
        assert_eq!(
            project_verdict(Some(3), None),
            ProjectVerdict::NotChecked { datasets: 3 }
        );
        assert_eq!(
            project_verdict(Some(3), Some((3, 0))),
            ProjectVerdict::Ready { bound: 3 }
        );
        assert_eq!(
            project_verdict(Some(3), Some((1, 2))),
            ProjectVerdict::NotReady { missing: 2 }
        );
    }

    #[test]
    fn collect_and_export_enforce_typed_file_and_byte_limits() {
        let src = tempfile::tempdir().expect("src");
        let dst = tempfile::tempdir().expect("dst");
        std::fs::write(src.path().join("a.txt"), b"hello").unwrap();
        std::fs::write(src.path().join("b.txt"), b"world").unwrap();
        assert_eq!(
            collect_project_files_with_limits(src.path(), 1, 1024),
            Err(ProjectScanError::Limit(ProjectScanLimit::TooManyFiles {
                max_files: 1
            }))
        );
        assert_eq!(
            collect_project_files_with_limits(src.path(), 10, 4),
            Err(ProjectScanError::Limit(ProjectScanLimit::TooManyBytes {
                max_bytes: 4
            }))
        );

        let mut manifest = manifest();
        let data = b"bundle payload";
        std::fs::create_dir_all(src.path().join("samples")).unwrap();
        std::fs::write(src.path().join("samples/doc.txt"), data).unwrap();
        manifest.sample_bundle = Some(sqlly_retrieval::SampleBundle {
            files: vec![sqlly_retrieval::BundleFile {
                path: "samples/doc.txt".into(),
                sha256: sqlly_retrieval::bundle_file_sha256(data),
                bytes: data.len() as u64,
                content: "sample".into(),
            }],
        });

        assert_eq!(
            export_file_set_with_limits(&manifest, src.path(), 1, 1024 * 1024),
            Err(ProjectScanError::Limit(ProjectScanLimit::TooManyFiles {
                max_files: 1
            }))
        );
        assert_eq!(
            export_file_set_with_limits(&manifest, src.path(), 10, 10),
            Err(ProjectScanError::Limit(ProjectScanLimit::TooManyBytes {
                max_bytes: 10
            }))
        );

        let cancel = sqlly_lance::CancellationToken::new();
        assert_eq!(
            export_project_files_with_limits(
                &manifest,
                src.path(),
                dst.path(),
                1,
                1024 * 1024,
                &cancel
            ),
            Err(ProjectScanError::Limit(ProjectScanLimit::TooManyFiles {
                max_files: 1
            }))
        );
        assert_eq!(
            export_project_files_with_limits(&manifest, src.path(), dst.path(), 10, 10, &cancel),
            Err(ProjectScanError::Limit(ProjectScanLimit::TooManyBytes {
                max_bytes: 10
            }))
        );
        assert!(
            export_project_files_with_limits(
                &manifest,
                src.path(),
                dst.path(),
                10,
                1024 * 1024,
                &cancel
            )
            .expect("export")
        );
        assert_eq!(
            std::fs::read(dst.path().join("samples/doc.txt")).unwrap(),
            data
        );
        assert!(dst.path().join(PROJECT_MANIFEST_FILE).exists());

        cancel.cancel();
        let dst2 = tempfile::tempdir().expect("dst2");
        assert!(
            !export_project_files_with_limits(
                &manifest,
                src.path(),
                dst2.path(),
                10,
                1024 * 1024,
                &cancel
            )
            .expect("cancelled")
        );
        assert!(!dst2.path().join(PROJECT_MANIFEST_FILE).exists());
    }
}
