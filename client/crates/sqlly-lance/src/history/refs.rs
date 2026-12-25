//! Tags, branches, and read-only checkouts by reference (spec VER / WOW-06).
//!
//! Tags and branches are Lance format features, so embedded LanceDB tables are handled through
//! their underlying dataset. Branching is never presented as merging: Lance 15 has no branch
//! merge, and [`DatasetRefs::branch_merge`] says so explicitly.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use lance::Dataset;
use lance::dataset::refs::{BranchContents, Ref, TagContents};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::LanceAdapter;
use crate::adapter::validate_table_name;
use crate::error::{LanceError, Result};
use crate::model::CapabilityKind;
use crate::stream::cancellable;

/// The name Lance reserves for the default branch.
pub const MAIN_BRANCH: &str = "main";
const MAX_REF_NAME_BYTES: usize = 200;
const MAX_LINEAGE_DEPTH: usize = 64;

/// A tag, branch, or version to read from or branch off.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefSelector {
    /// A main-branch version number.
    Version(u64),
    /// A named tag.
    Tag(String),
    /// The latest version of a branch (`main` is the default branch).
    Branch(String),
    /// One version of one branch.
    BranchVersion { branch: String, version: u64 },
}

impl RefSelector {
    fn validate(&self) -> Result<()> {
        match self {
            Self::Version(version) | Self::BranchVersion { version, .. } if *version == 0 => Err(
                LanceError::invalid_input("version", "dataset versions start at 1"),
            ),
            Self::Tag(name) => validate_ref_name("tag", name),
            Self::Branch(name) | Self::BranchVersion { branch: name, .. } => {
                validate_ref_name("branch", name)
            }
            Self::Version(_) => Ok(()),
        }
    }

    fn to_lance(&self) -> Ref {
        match self {
            Self::Version(version) => Ref::from((MAIN_BRANCH, *version)),
            Self::Tag(name) => Ref::from(name.as_str()),
            Self::Branch(name) => Ref::from((name.as_str(), None)),
            Self::BranchVersion { branch, version } => Ref::from((branch.as_str(), *version)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagInfo {
    pub name: String,
    /// `None` is the main branch.
    pub branch: Option<String>,
    pub version: u64,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
    pub metadata: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchInfo {
    pub name: String,
    /// `None` means the branch was created from the main branch.
    pub parent_branch: Option<String>,
    pub parent_version: u64,
    pub created_at: Option<DateTime<Utc>>,
    pub metadata: BTreeMap<String, String>,
}

/// One step of a branch's ancestry: the parent branch (`None` is main) and the version it
/// branched from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineageStep {
    pub branch: Option<String>,
    pub version: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CurrentRef {
    /// `None` is the main branch.
    pub branch: Option<String>,
    pub head_version: u64,
    /// Nearest parent first. Empty on main. Only lineage that Lance records is shown.
    pub lineage: Vec<LineageStep>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BranchMergeSupport {
    /// Lance 15 can create and read branches but cannot merge one into another.
    Unsupported { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatasetRefs {
    pub table: String,
    pub current: CurrentRef,
    /// Sorted by name.
    pub tags: Vec<TagInfo>,
    /// Sorted by name.
    pub branches: Vec<BranchInfo>,
    pub branch_merge: BranchMergeSupport,
}

/// A read-only adapter pinned to one reference. Its single table keeps the source table name.
#[derive(Clone)]
pub struct RefCheckout {
    pub adapter: LanceAdapter,
    pub table: String,
    pub reference: RefSelector,
    /// `None` is the main branch.
    pub branch: Option<String>,
    pub version: u64,
}

impl std::fmt::Debug for RefCheckout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RefCheckout")
            .field("table", &self.table)
            .field("reference", &self.reference)
            .field("branch", &self.branch)
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

/// Where a safe experiment lives. A branch shares unchanged files with its source; a copy is a
/// fully independent dataset at a user-chosen path. Neither is merged back automatically.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExperimentTarget {
    Branch(BranchInfo),
    Copy(DisposableCopy),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisposableCopy {
    /// The new raw `.lance` dataset; open it with `LanceAdapter::open_writable_raw`.
    pub path: PathBuf,
    /// The table name the copy opens under (its directory name without `.lance`).
    pub copy_table: String,
    pub source_table: String,
    pub source: RefSelector,
    pub source_version: u64,
    pub copy_version: u64,
}

impl LanceAdapter {
    /// Lists tags, branches, and the current branch head with its recorded lineage.
    pub async fn list_refs(
        &self,
        table: &str,
        cancellation: &CancellationToken,
    ) -> Result<DatasetRefs> {
        self.capabilities()
            .require_read(CapabilityKind::VersionRefs, "list tags and branches")?;
        let dataset = self.ref_dataset(table, cancellation).await?;
        let (tags, branches) = cancellable(
            async {
                let tags = dataset
                    .tags()
                    .list()
                    .await
                    .map_err(LanceError::lance("list tags"))?;
                let branches = dataset
                    .list_branches()
                    .await
                    .map_err(LanceError::lance("list branches"))?;
                Ok((tags, branches))
            },
            cancellation,
        )
        .await?;
        let current_branch = dataset.branch_location().branch;
        let lineage = lineage(current_branch.as_deref(), &branches);
        let mut tags = tags
            .into_iter()
            .map(|(name, contents)| tag_info(name, contents))
            .collect::<Vec<_>>();
        tags.sort_by(|left, right| left.name.cmp(&right.name));
        let mut branches = branches
            .into_iter()
            .map(|(name, contents)| branch_info(name, contents))
            .collect::<Vec<_>>();
        branches.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(DatasetRefs {
            table: table.to_owned(),
            current: CurrentRef {
                branch: current_branch,
                head_version: dataset.version_id(),
                lineage,
            },
            tags,
            branches,
            branch_merge: BranchMergeSupport::Unsupported {
                reason: "Lance 15.0.0 has no branch merge; promote a change by restoring or re-applying it on main".to_owned(),
            },
        })
    }

    /// Tags a retained version. Tagged versions are protected from version cleanup.
    pub async fn create_tag(
        &self,
        table: &str,
        name: &str,
        target: RefSelector,
        cancellation: &CancellationToken,
    ) -> Result<TagInfo> {
        self.capabilities()
            .require(CapabilityKind::RefManagement, "create tag")?;
        validate_ref_name("tag", name)?;
        target.validate()?;
        let dataset = self.head_dataset(table, cancellation).await?;
        cancellable(
            async {
                dataset
                    .tags()
                    .create(name, target.to_lance())
                    .await
                    .map_err(LanceError::lance("create tag"))?;
                let contents = dataset
                    .tags()
                    .get(name)
                    .await
                    .map_err(LanceError::lance("read created tag"))?;
                Ok(tag_info(name.to_owned(), contents))
            },
            cancellation,
        )
        .await
    }

    /// Deletes a tag only if it still points at `expected_version`.
    ///
    /// Deleting a tag removes its cleanup protection; the version itself is not deleted.
    pub async fn delete_tag(
        &self,
        table: &str,
        name: &str,
        expected_version: u64,
        cancellation: &CancellationToken,
    ) -> Result<()> {
        self.capabilities()
            .require(CapabilityKind::RefManagement, "delete tag")?;
        validate_ref_name("tag", name)?;
        let dataset = self.head_dataset(table, cancellation).await?;
        cancellable(
            async {
                let current = dataset
                    .tags()
                    .get(name)
                    .await
                    .map_err(LanceError::lance("read tag before delete"))?;
                if current.version != expected_version {
                    return Err(LanceError::StaleHead {
                        expected: expected_version,
                        actual: current.version,
                    });
                }
                dataset
                    .tags()
                    .delete(name)
                    .await
                    .map_err(LanceError::lance("delete tag"))
            },
            cancellation,
        )
        .await
    }

    /// Creates a branch from a retained reference. The source branch is not modified.
    pub async fn create_branch(
        &self,
        table: &str,
        name: &str,
        from: RefSelector,
        cancellation: &CancellationToken,
    ) -> Result<BranchInfo> {
        self.capabilities()
            .require(CapabilityKind::RefManagement, "create branch")?;
        validate_ref_name("branch", name)?;
        if name == MAIN_BRANCH {
            return Err(LanceError::invalid_input(
                "branch",
                "`main` is reserved for the default branch",
            ));
        }
        from.validate()?;
        let mut dataset = self.head_dataset(table, cancellation).await?;
        cancellable(
            async {
                dataset
                    .create_branch(name, from.to_lance(), None)
                    .await
                    .map_err(LanceError::lance("create branch"))?;
                let contents = dataset
                    .branches()
                    .get(name)
                    .await
                    .map_err(LanceError::lance("read created branch"))?;
                Ok(branch_info(name.to_owned(), contents))
            },
            cancellation,
        )
        .await
    }

    /// Deletes a branch and its branch-only files. Main and other branches are untouched.
    pub async fn delete_branch(
        &self,
        table: &str,
        name: &str,
        cancellation: &CancellationToken,
    ) -> Result<()> {
        self.capabilities()
            .require(CapabilityKind::RefManagement, "delete branch")?;
        validate_ref_name("branch", name)?;
        if name == MAIN_BRANCH {
            return Err(LanceError::invalid_input(
                "branch",
                "the main branch cannot be deleted",
            ));
        }
        let mut dataset = self.head_dataset(table, cancellation).await?;
        cancellable(
            async {
                dataset
                    .delete_branch(name)
                    .await
                    .map_err(LanceError::lance("delete branch"))
            },
            cancellation,
        )
        .await
    }

    /// Opens a read-only view of `table` at a tag, branch, or version without moving head.
    pub async fn checkout_ref(
        &self,
        table: &str,
        reference: RefSelector,
        cancellation: &CancellationToken,
    ) -> Result<RefCheckout> {
        self.capabilities()
            .require_read(CapabilityKind::VersionRefs, "check out reference")?;
        reference.validate()?;
        let base = self.ref_dataset(table, cancellation).await?;
        let checked_out = cancellable(
            async {
                base.checkout_version(reference.to_lance())
                    .await
                    .map_err(LanceError::lance("check out reference"))
            },
            cancellation,
        )
        .await?;
        let branch = checked_out.branch_location().branch;
        let version = checked_out.version_id();
        Ok(RefCheckout {
            adapter: self.read_only_view(checked_out, table.to_owned()),
            table: table.to_owned(),
            reference,
            branch,
            version,
        })
    }

    /// Creates an experiment branch from a retained version.
    ///
    /// When branching fails (for example on a storage format without branch support) nothing is
    /// copied implicitly; call [`Self::create_disposable_copy`] with an explicitly named target.
    pub async fn create_experiment_branch(
        &self,
        table: &str,
        name: &str,
        version: u64,
        cancellation: &CancellationToken,
    ) -> Result<ExperimentTarget> {
        self.create_branch(table, name, RefSelector::Version(version), cancellation)
            .await
            .map(ExperimentTarget::Branch)
    }

    /// Deep-copies one retained version into a new raw dataset at `destination`.
    ///
    /// The destination must be a new directory ending in `.lance` outside the source dataset.
    /// The source dataset is only read.
    pub async fn create_disposable_copy(
        &self,
        table: &str,
        source: RefSelector,
        destination: &Path,
        cancellation: &CancellationToken,
    ) -> Result<DisposableCopy> {
        self.capabilities()
            .require(CapabilityKind::DisposableCopy, "create disposable copy")?;
        source.validate()?;
        let mut dataset = self.head_dataset(table, cancellation).await?;
        let dest_owned = destination.to_path_buf();
        let source_uri = dataset.uri().to_owned();
        let destination = tokio::task::spawn_blocking(move || {
            validate_copy_destination(&dest_owned, &source_uri)
        })
        .await
        .map_err(|error| LanceError::InvalidPath {
            path: destination.to_path_buf(),
            reason: format!("validate copy destination task failed: {error}"),
        })??;
        let target_uri =
            crate::path::sdk_path(&destination).ok_or_else(|| LanceError::InvalidPath {
                path: destination.clone(),
                reason: "local paths must be valid UTF-8 for the Lance SDK".to_owned(),
            })?;
        let source_version = cancellable(
            async {
                dataset
                    .checkout_version(source.to_lance())
                    .await
                    .map(|checked_out| checked_out.version_id())
                    .map_err(LanceError::lance("resolve disposable copy source"))
            },
            cancellation,
        )
        .await?;
        let copy = cancellable(
            async {
                dataset
                    .deep_clone(&target_uri, source.to_lance(), None)
                    .await
                    .map_err(LanceError::lance("create disposable copy"))
            },
            cancellation,
        )
        .await?;
        let copy_table = destination
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default()
            .to_owned();
        Ok(DisposableCopy {
            copy_table,
            path: destination,
            source_table: table.to_owned(),
            source,
            source_version,
            copy_version: copy.version_id(),
        })
    }

    /// The handle used for reference reads: a raw view's own dataset, otherwise the main head.
    async fn ref_dataset(&self, table: &str, cancellation: &CancellationToken) -> Result<Dataset> {
        validate_table_name(table)?;
        if let crate::adapter::Inner::Raw { dataset, .. } = &self.inner
            && !self.is_writable()
            && crate::adapter::dataset_snapshot(dataset)
                .branch_location()
                .branch
                .is_some()
        {
            let snapshot = crate::adapter::dataset_snapshot(dataset);
            return Ok(snapshot.as_ref().clone());
        }
        self.head_dataset(table, cancellation).await
    }
}

fn validate_ref_name(parameter: &'static str, name: &str) -> Result<()> {
    if name.trim().is_empty()
        || name.len() > MAX_REF_NAME_BYTES
        || name.contains(['\0', '\\'])
        || name.trim() != name
    {
        return Err(LanceError::invalid_input(
            parameter,
            format!(
                "{parameter} names must be nonempty, trimmed, at most {MAX_REF_NAME_BYTES} bytes, and contain no NUL or backslash"
            ),
        ));
    }
    Ok(())
}

fn validate_copy_destination(destination: &Path, source_uri: &str) -> Result<PathBuf> {
    let invalid = |reason: &str| LanceError::InvalidPath {
        path: destination.to_path_buf(),
        reason: reason.to_owned(),
    };
    if !destination.is_absolute() {
        return Err(invalid("the copy destination must be an absolute path"));
    }
    if destination.extension().and_then(|value| value.to_str()) != Some("lance") {
        return Err(invalid(
            "the copy destination must be a directory name ending in .lance",
        ));
    }
    if destination.exists() {
        return Err(invalid("the copy destination already exists"));
    }
    let parent = destination
        .parent()
        .ok_or_else(|| invalid("the copy destination needs a parent directory"))?;
    let parent = std::fs::canonicalize(parent)
        .map_err(|_| invalid("the copy destination's parent directory must exist"))?;
    let destination = parent.join(
        destination
            .file_name()
            .ok_or_else(|| invalid("the copy destination needs a directory name"))?,
    );
    let source_path = local_path_from_uri(source_uri);
    let source = std::fs::canonicalize(&source_path).unwrap_or(source_path);
    if destination.starts_with(&source) || source.starts_with(&destination) {
        return Err(invalid(
            "the copy destination must not overlap the source dataset",
        ));
    }
    Ok(destination)
}

fn local_path_from_uri(uri: &str) -> PathBuf {
    let Some(mut rest) = uri.strip_prefix("file://") else {
        return PathBuf::from(uri);
    };
    if let Some(after_localhost) = rest.strip_prefix("localhost")
        && after_localhost.starts_with('/')
    {
        rest = after_localhost;
    }
    // Strip the leading `/` from Windows file URIs like `file:///C:/data/t.lance`.
    let bytes = rest.as_bytes();
    if bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' {
        rest = &rest[1..];
    }
    PathBuf::from(percent_decode_uri_path(rest))
}

fn percent_decode_uri_path(input: &str) -> String {
    if !input.contains('%') {
        return input.to_owned();
    }
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            decoded.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(decoded).unwrap_or_else(|_| input.to_owned())
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn tag_info(name: String, contents: TagContents) -> TagInfo {
    TagInfo {
        name,
        branch: contents.branch,
        version: contents.version,
        created_at: contents.created_at,
        updated_at: contents.updated_at,
        metadata: contents.metadata.into_iter().collect(),
    }
}

fn branch_info(name: String, contents: BranchContents) -> BranchInfo {
    BranchInfo {
        name,
        parent_branch: contents.parent_branch,
        parent_version: contents.parent_version,
        created_at: i64::try_from(contents.create_at)
            .ok()
            .and_then(|seconds| DateTime::from_timestamp(seconds, 0)),
        metadata: contents.metadata.into_iter().collect(),
    }
}

fn lineage(
    branch: Option<&str>,
    branches: &std::collections::HashMap<String, BranchContents>,
) -> Vec<LineageStep> {
    let mut steps = Vec::new();
    let mut cursor = branch.map(ToOwned::to_owned);
    while let Some(name) = cursor.take() {
        let Some(contents) = branches.get(&name) else {
            break;
        };
        steps.push(LineageStep {
            branch: contents.parent_branch.clone(),
            version: contents.parent_version,
        });
        if steps.len() >= MAX_LINEAGE_DEPTH {
            break;
        }
        cursor = contents.parent_branch.clone();
    }
    steps
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_file_uris_including_windows_drive_letters_and_percent_escapes() {
        assert_eq!(
            local_path_from_uri("file:///tmp/items.lance"),
            PathBuf::from("/tmp/items.lance")
        );
        assert_eq!(
            local_path_from_uri("file://localhost/tmp/items.lance"),
            PathBuf::from("/tmp/items.lance")
        );
        assert_eq!(
            local_path_from_uri("file:///C:/Users/me/items.lance"),
            PathBuf::from("C:/Users/me/items.lance")
        );
        assert_eq!(
            local_path_from_uri("file:///tmp/my%20data/items.lance"),
            PathBuf::from("/tmp/my data/items.lance")
        );
        assert_eq!(
            local_path_from_uri("/var/data/items.lance"),
            PathBuf::from("/var/data/items.lance")
        );
    }
}
