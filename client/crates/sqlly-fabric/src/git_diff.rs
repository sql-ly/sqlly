//! Live Workspace vs. Git Branch Diff Inspector.
//!
//! Reads a local Microsoft Fabric Git checkout (directories containing
//! `.platform` JSON metadata and sibling item definition files), normalizes
//! line endings (`\r\n` -> `\n`) so Windows, macOS, and Linux behave
//! identically, pairs local items with live workspace [`DecodedDefinition`]s,
//! incorporates optional `git/status` entries, and produces per-part line diffs
//! using [`crate::snapshot::line_diff`].

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Digest as _;

use crate::definition::{
    DecodedDefinition, DecodedPart, PartKind, normalize_json_for_diff, part_kind,
};
use crate::model::{ItemType, ResourceKey};
use crate::snapshot::{DiffLine, LineDiff, line_diff};
use crate::workspace_meta::GitChange;

/// Default line budget per side when computing unified line diffs.
pub const DEFAULT_MAX_DIFF_LINES: usize = 4_000;

/// Live Fabric item paired with its decoded definition from the REST API.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveGitItem {
    pub key: ResourceKey,
    pub display_name: String,
    pub item_type: ItemType,
    pub definition: DecodedDefinition,
}

impl LiveGitItem {
    /// Extracts `config.logicalId` from the item's `.platform` part if present.
    pub fn platform_logical_id(&self) -> Option<String> {
        self.definition
            .parts
            .iter()
            .find(|p| p.path.eq_ignore_ascii_case(".platform"))
            .and_then(|p| p.text.as_deref())
            .and_then(parse_platform_meta)
            .and_then(|m| m.logical_id)
    }
}

/// One file read from a local Fabric Git item directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalGitPart {
    /// POSIX relative path inside the item directory (e.g. `notebook-content.py`).
    pub path: String,
    pub kind: PartKind,
    pub bytes: Vec<u8>,
    /// Lowercase hex SHA-256 of normalized bytes (LF for UTF-8 text).
    pub sha256: String,
    /// UTF-8 text with `\r\n` normalized to `\n` when `kind != PartKind::Binary`.
    pub text: Option<String>,
}

/// One Fabric item discovered in a local Git checkout directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalGitItem {
    pub logical_id: Option<String>,
    pub display_name: String,
    pub item_type: ItemType,
    /// POSIX relative path of the item folder from `repo_root`.
    pub relative_dir: String,
    pub parts: Vec<LocalGitPart>,
}

/// One change entry from Fabric `GET /v1/workspaces/{ws}/git/status`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitStatusEntry {
    pub logical_id: Option<String>,
    pub item_id: Option<String>,
    pub display_name: String,
    pub item_type: String,
    pub workspace_change: Option<String>,
    pub remote_change: Option<String>,
    pub conflict_type: Option<String>,
}

impl From<&GitChange> for GitStatusEntry {
    fn from(change: &GitChange) -> Self {
        Self {
            logical_id: None,
            item_id: change.item_id.clone(),
            display_name: change.display_name.clone(),
            item_type: change.item_type.clone(),
            workspace_change: change.workspace_change.clone(),
            remote_change: change.remote_change.clone(),
            conflict_type: change.conflict_type.clone(),
        }
    }
}

/// Sync state of an item comparing live Fabric workspace vs. local Git branch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum GitSyncStatus {
    InSync,
    LiveOnly,
    GitOnly,
    Modified,
    Conflict,
}

impl GitSyncStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::InSync => "In Sync",
            Self::LiveOnly => "Live Only",
            Self::GitOnly => "Git Only",
            Self::Modified => "Modified",
            Self::Conflict => "Conflict",
        }
    }
}

/// How a live item and local Git item were paired.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GitPairBasis {
    LogicalId,
    TypeAndName,
    Unpaired,
}

/// Kind of per-part difference between local Git and live Fabric workspace.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GitPartDiffKind {
    AddedInLive,
    AddedInGit,
    Modified,
    BinaryChanged,
}

impl GitPartDiffKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::AddedInLive => "Added in Live",
            Self::AddedInGit => "Added in Git",
            Self::Modified => "Modified",
            Self::BinaryChanged => "Binary Changed",
        }
    }
}

/// Per-part diff between local Git (`before`) and live workspace (`after`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitPartDiff {
    pub path: String,
    pub kind: GitPartDiffKind,
    pub part_kind: PartKind,
    pub lines_added: usize,
    pub lines_removed: usize,
    pub diff: Option<LineDiff>,
}

/// Diff summary for a single Fabric item across live workspace and local Git.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitItemDiff {
    pub display_name: String,
    pub item_type: ItemType,
    pub logical_id: Option<String>,
    pub live_key: Option<ResourceKey>,
    pub local_dir: Option<String>,
    pub pair_basis: GitPairBasis,
    pub status: GitSyncStatus,
    pub conflict_reason: Option<String>,
    pub part_diffs: Vec<GitPartDiff>,
}

/// Full comparison between a live Fabric workspace and a local Git checkout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitWorkspaceDiff {
    pub items: Vec<GitItemDiff>,
    pub in_sync_count: usize,
    pub live_only_count: usize,
    pub git_only_count: usize,
    pub modified_count: usize,
    pub conflict_count: usize,
}

struct PlatformMeta {
    logical_id: Option<String>,
    display_name: Option<String>,
    item_type: Option<String>,
}

fn parse_platform_meta(text: &str) -> Option<PlatformMeta> {
    let clean = text.strip_prefix('\u{feff}').unwrap_or(text);
    let val: Value = serde_json::from_str(clean).ok()?;
    let logical_id = val
        .get("config")
        .and_then(|c| c.get("logicalId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let display_name = val
        .get("metadata")
        .and_then(|m| m.get("displayName"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let item_type = val
        .get("metadata")
        .and_then(|m| m.get("type"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Some(PlatformMeta {
        logical_id,
        display_name,
        item_type,
    })
}

/// Reads all Fabric items (directories containing a `.platform` JSON file)
/// from a local Git repository checkout.
///
/// All UTF-8 text files have `\r\n` normalized to `\n` so diffs and hashes are
/// identical across macOS, Linux, and Windows.
pub fn read_local_git_items(repo_root: &Path) -> Result<Vec<LocalGitItem>, String> {
    if !repo_root.exists() {
        return Err(format!(
            "local git directory `{}` does not exist",
            repo_root.display()
        ));
    }
    if !repo_root.is_dir() {
        return Err(format!(
            "local git path `{}` is not a directory",
            repo_root.display()
        ));
    }

    let mut item_dirs: Vec<std::path::PathBuf> = Vec::new();
    find_platform_dirs(repo_root, &mut item_dirs)?;
    item_dirs.sort();

    let mut items: Vec<LocalGitItem> = Vec::with_capacity(item_dirs.len());
    for dir in item_dirs {
        let platform_path = dir.join(".platform");
        let platform_bytes = fs::read(&platform_path)
            .map_err(|e| format!("failed to read `{}`: {e}", platform_path.display()))?;
        let platform_text = String::from_utf8_lossy(&platform_bytes).replace("\r\n", "\n");
        let meta = parse_platform_meta(&platform_text)
            .ok_or_else(|| format!("invalid .platform JSON in `{}`", platform_path.display()))?;

        let folder_name = dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unnamed");
        let (fallback_name, fallback_type) = split_folder_name(folder_name);

        let display_name = meta.display_name.unwrap_or(fallback_name);
        let item_type = meta
            .item_type
            .as_deref()
            .map(ItemType::from_api)
            .unwrap_or(fallback_type);

        let rel_dir = dir
            .strip_prefix(repo_root)
            .unwrap_or(&dir)
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");

        let mut parts: Vec<LocalGitPart> = Vec::new();
        collect_item_parts(&dir, &dir, &mut parts)?;
        parts.sort_by(|a, b| a.path.cmp(&b.path));

        items.push(LocalGitItem {
            logical_id: meta.logical_id,
            display_name,
            item_type,
            relative_dir: rel_dir,
            parts,
        });
    }

    items.sort_by(|a, b| {
        a.relative_dir
            .cmp(&b.relative_dir)
            .then_with(|| a.display_name.cmp(&b.display_name))
    });

    Ok(items)
}

fn find_platform_dirs(dir: &Path, out: &mut Vec<std::path::PathBuf>) -> Result<(), String> {
    let entries = fs::read_dir(dir)
        .map_err(|e| format!("failed to read directory `{}`: {e}", dir.display()))?;
    let mut subdirs: Vec<std::path::PathBuf> = Vec::new();
    let mut has_platform = false;

    for entry in entries {
        let entry =
            entry.map_err(|e| format!("failed to read dir entry in `{}`: {e}", dir.display()))?;
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str == ".git" {
            continue;
        }
        if name_str == ".platform" && path.is_file() {
            has_platform = true;
        } else if path.is_dir() {
            subdirs.push(path);
        }
    }

    if has_platform {
        out.push(dir.to_path_buf());
        // Item directories do not nest other Fabric items; stop descending.
        return Ok(());
    }

    for sub in subdirs {
        find_platform_dirs(&sub, out)?;
    }
    Ok(())
}

fn collect_item_parts(
    item_root: &Path,
    cur: &Path,
    out: &mut Vec<LocalGitPart>,
) -> Result<(), String> {
    let entries = fs::read_dir(cur)
        .map_err(|e| format!("failed to read directory `{}`: {e}", cur.display()))?;
    for entry in entries {
        let entry =
            entry.map_err(|e| format!("failed to read entry in `{}`: {e}", cur.display()))?;
        let path = entry.path();
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        if path.is_dir() {
            collect_item_parts(item_root, &path, out)?;
        } else if path.is_file() {
            let rel = path
                .strip_prefix(item_root)
                .unwrap_or(&path)
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            let raw_bytes = fs::read(&path)
                .map_err(|e| format!("failed to read file `{}`: {e}", path.display()))?;
            let mut kind = part_kind(&rel, &raw_bytes);
            let (bytes, text) = if kind == PartKind::Binary {
                (raw_bytes, None)
            } else {
                match String::from_utf8(raw_bytes.clone()) {
                    Ok(s) => {
                        let normalized = s.replace("\r\n", "\n");
                        let norm_bytes = normalized.as_bytes().to_vec();
                        (norm_bytes, Some(normalized))
                    }
                    Err(_) => {
                        kind = PartKind::Binary;
                        (raw_bytes, None)
                    }
                }
            };
            let sha256 = sha256_hex(&bytes);
            out.push(LocalGitPart {
                path: rel,
                kind,
                bytes,
                sha256,
                text,
            });
        }
    }
    Ok(())
}

fn split_folder_name(folder_name: &str) -> (String, ItemType) {
    if let Some((stem, ext)) = folder_name.rsplit_once('.')
        && !stem.is_empty()
        && !ext.is_empty()
    {
        return (stem.to_string(), ItemType::from_api(ext));
    }
    (folder_name.to_string(), ItemType::Other("Unknown".into()))
}

fn sha256_hex(bytes: &[u8]) -> String {
    sha2::Sha256::digest(bytes)
        .iter()
        .fold(String::with_capacity(64), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// Compares live Fabric workspace items against local Git checkout items and
/// optional `git/status` entries.
pub fn diff_workspace_vs_git(
    live: &[LiveGitItem],
    local: &[LocalGitItem],
    git_status: &[GitStatusEntry],
) -> GitWorkspaceDiff {
    let mut matched_local: Vec<bool> = vec![false; local.len()];
    let mut matched_live: Vec<bool> = vec![false; live.len()];

    // Index local items by lowercase logicalId.
    let mut local_by_id: BTreeMap<String, usize> = BTreeMap::new();
    for (idx, item) in local.iter().enumerate() {
        if let Some(lid) = item.logical_id.as_deref() {
            local_by_id.entry(lid.to_ascii_lowercase()).or_insert(idx);
        }
    }

    let mut pairs: Vec<(Option<usize>, Option<usize>, GitPairBasis)> = Vec::new();

    // Pass 1: pair by logicalId (from live `.platform` or `key.item_id`).
    for (li, l_item) in live.iter().enumerate() {
        let candidate_ids = [
            l_item.platform_logical_id(),
            Some(l_item.key.item_id.clone()),
        ];
        let found = candidate_ids.iter().flatten().find_map(|id| {
            let idx = *local_by_id.get(&id.to_ascii_lowercase())?;
            if !matched_local[idx] { Some(idx) } else { None }
        });
        if let Some(loc_idx) = found {
            matched_live[li] = true;
            matched_local[loc_idx] = true;
            pairs.push((Some(li), Some(loc_idx), GitPairBasis::LogicalId));
        }
    }

    // Pass 2: fallback pair by `(item_type, display_name.to_ascii_lowercase())`.
    let mut local_by_name: BTreeMap<(ItemType, String), Vec<usize>> = BTreeMap::new();
    for (idx, item) in local.iter().enumerate() {
        if !matched_local[idx] {
            local_by_name
                .entry((
                    item.item_type.clone(),
                    item.display_name.to_ascii_lowercase(),
                ))
                .or_default()
                .push(idx);
        }
    }

    for (li, l_item) in live.iter().enumerate() {
        if matched_live[li] {
            continue;
        }
        let key = (
            l_item.item_type.clone(),
            l_item.display_name.to_ascii_lowercase(),
        );
        if let Some(list) = local_by_name.get_mut(&key)
            && let Some(pos) = list.iter().position(|&idx| !matched_local[idx])
        {
            let loc_idx = list.remove(pos);
            matched_live[li] = true;
            matched_local[loc_idx] = true;
            pairs.push((Some(li), Some(loc_idx), GitPairBasis::TypeAndName));
        }
    }

    // Remaining unpaired live items.
    for (li, &used) in matched_live.iter().enumerate() {
        if !used {
            pairs.push((Some(li), None, GitPairBasis::Unpaired));
        }
    }
    // Remaining unpaired local items.
    for (loc_idx, &used) in matched_local.iter().enumerate() {
        if !used {
            pairs.push((None, Some(loc_idx), GitPairBasis::Unpaired));
        }
    }

    let mut items: Vec<GitItemDiff> = Vec::with_capacity(pairs.len());
    for (live_opt, local_opt, basis) in pairs {
        let diff = match (live_opt, local_opt) {
            (Some(li), Some(loc_idx)) => {
                let l_item = &live[li];
                let g_item = &local[loc_idx];
                let part_diffs = diff_parts(&l_item.definition.parts, &g_item.parts);
                let logical_id = g_item
                    .logical_id
                    .clone()
                    .or_else(|| l_item.platform_logical_id());
                let conflict_reason = find_conflict(
                    git_status,
                    logical_id.as_deref(),
                    Some(l_item.key.item_id.as_str()),
                    &l_item.display_name,
                    l_item.item_type.api_name(),
                );
                let status = if conflict_reason.is_some() {
                    GitSyncStatus::Conflict
                } else if part_diffs.is_empty() {
                    GitSyncStatus::InSync
                } else {
                    GitSyncStatus::Modified
                };
                GitItemDiff {
                    display_name: l_item.display_name.clone(),
                    item_type: l_item.item_type.clone(),
                    logical_id,
                    live_key: Some(l_item.key.clone()),
                    local_dir: Some(g_item.relative_dir.clone()),
                    pair_basis: basis,
                    status,
                    conflict_reason,
                    part_diffs,
                }
            }
            (Some(li), None) => {
                let l_item = &live[li];
                let logical_id = l_item.platform_logical_id();
                let conflict_reason = find_conflict(
                    git_status,
                    logical_id.as_deref(),
                    Some(l_item.key.item_id.as_str()),
                    &l_item.display_name,
                    l_item.item_type.api_name(),
                );
                let status = if conflict_reason.is_some() {
                    GitSyncStatus::Conflict
                } else {
                    GitSyncStatus::LiveOnly
                };
                GitItemDiff {
                    display_name: l_item.display_name.clone(),
                    item_type: l_item.item_type.clone(),
                    logical_id,
                    live_key: Some(l_item.key.clone()),
                    local_dir: None,
                    pair_basis: basis,
                    status,
                    conflict_reason,
                    part_diffs: Vec::new(),
                }
            }
            (None, Some(loc_idx)) => {
                let g_item = &local[loc_idx];
                let conflict_reason = find_conflict(
                    git_status,
                    g_item.logical_id.as_deref(),
                    None,
                    &g_item.display_name,
                    g_item.item_type.api_name(),
                );
                let status = if conflict_reason.is_some() {
                    GitSyncStatus::Conflict
                } else {
                    GitSyncStatus::GitOnly
                };
                GitItemDiff {
                    display_name: g_item.display_name.clone(),
                    item_type: g_item.item_type.clone(),
                    logical_id: g_item.logical_id.clone(),
                    live_key: None,
                    local_dir: Some(g_item.relative_dir.clone()),
                    pair_basis: basis,
                    status,
                    conflict_reason,
                    part_diffs: Vec::new(),
                }
            }
            (None, None) => continue,
        };
        items.push(diff);
    }

    items.sort_by(|a, b| {
        status_sort_rank(a.status)
            .cmp(&status_sort_rank(b.status))
            .then_with(|| a.item_type.cmp(&b.item_type))
            .then_with(|| a.display_name.cmp(&b.display_name))
    });

    let in_sync_count = items
        .iter()
        .filter(|i| i.status == GitSyncStatus::InSync)
        .count();
    let live_only_count = items
        .iter()
        .filter(|i| i.status == GitSyncStatus::LiveOnly)
        .count();
    let git_only_count = items
        .iter()
        .filter(|i| i.status == GitSyncStatus::GitOnly)
        .count();
    let modified_count = items
        .iter()
        .filter(|i| i.status == GitSyncStatus::Modified)
        .count();
    let conflict_count = items
        .iter()
        .filter(|i| i.status == GitSyncStatus::Conflict)
        .count();

    GitWorkspaceDiff {
        items,
        in_sync_count,
        live_only_count,
        git_only_count,
        modified_count,
        conflict_count,
    }
}

fn status_sort_rank(status: GitSyncStatus) -> u8 {
    match status {
        GitSyncStatus::Conflict => 0,
        GitSyncStatus::Modified => 1,
        GitSyncStatus::LiveOnly => 2,
        GitSyncStatus::GitOnly => 3,
        GitSyncStatus::InSync => 4,
    }
}

fn find_conflict(
    git_status: &[GitStatusEntry],
    logical_id: Option<&str>,
    item_id: Option<&str>,
    display_name: &str,
    item_type: &str,
) -> Option<String> {
    for entry in git_status {
        let id_match = logical_id.is_some_and(|lid| {
            entry
                .logical_id
                .as_deref()
                .is_some_and(|e| e.eq_ignore_ascii_case(lid))
        }) || item_id.is_some_and(|iid| {
            entry
                .item_id
                .as_deref()
                .is_some_and(|e| e.eq_ignore_ascii_case(iid))
        });
        let name_match = entry.display_name.eq_ignore_ascii_case(display_name)
            && entry.item_type.eq_ignore_ascii_case(item_type);

        if !(id_match || name_match) {
            continue;
        }

        if let Some(ct) = entry
            .conflict_type
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("None"))
        {
            return Some(format!("Git conflict: {ct}"));
        }
        if let (Some(ws), Some(rem)) = (
            entry.workspace_change.as_deref().filter(|s| !s.is_empty()),
            entry.remote_change.as_deref().filter(|s| !s.is_empty()),
        ) {
            return Some(format!("Diverged changes (workspace: {ws}, remote: {rem})"));
        }
    }
    None
}

fn diff_parts(live_parts: &[DecodedPart], local_parts: &[LocalGitPart]) -> Vec<GitPartDiff> {
    // Ignore `.platform` metadata when only one side includes it? No — if both have it we compare normalized JSON,
    // if live REST omits `.platform` (common for some Fabric item types), don't flag `.platform` alone as AddedInGit.
    let live_has_platform = live_parts
        .iter()
        .any(|p| p.path.eq_ignore_ascii_case(".platform"));

    let live_map: BTreeMap<String, &DecodedPart> = live_parts
        .iter()
        .map(|p| (p.path.replace('\\', "/"), p))
        .collect();
    let local_map: BTreeMap<String, &LocalGitPart> = local_parts
        .iter()
        .filter(|p| live_has_platform || !p.path.eq_ignore_ascii_case(".platform"))
        .map(|p| (p.path.replace('\\', "/"), p))
        .collect();

    let all_paths: BTreeSet<&str> = live_map
        .keys()
        .chain(local_map.keys())
        .map(String::as_str)
        .collect();

    let mut out: Vec<GitPartDiff> = Vec::new();
    for path in all_paths {
        match (local_map.get(path), live_map.get(path)) {
            (Some(local_part), Some(live_part)) => {
                let local_text = comparable_local_text(local_part);
                let live_text = comparable_live_text(live_part);
                match (local_text, live_text) {
                    (Some(before), Some(after)) => {
                        if before == after {
                            continue;
                        }
                        let ld = line_diff(&before, &after, DEFAULT_MAX_DIFF_LINES);
                        let (added, removed) = count_diff_lines(&ld);
                        out.push(GitPartDiff {
                            path: path.to_string(),
                            kind: GitPartDiffKind::Modified,
                            part_kind: live_part.kind,
                            lines_added: added,
                            lines_removed: removed,
                            diff: Some(ld),
                        });
                    }
                    _ => {
                        if local_part.sha256 != live_part.sha256 {
                            out.push(GitPartDiff {
                                path: path.to_string(),
                                kind: GitPartDiffKind::BinaryChanged,
                                part_kind: live_part.kind,
                                lines_added: 0,
                                lines_removed: 0,
                                diff: None,
                            });
                        }
                    }
                }
            }
            (None, Some(live_part)) => {
                let lines_added = comparable_live_text(live_part)
                    .map(|t| t.lines().count())
                    .unwrap_or(0);
                out.push(GitPartDiff {
                    path: path.to_string(),
                    kind: GitPartDiffKind::AddedInLive,
                    part_kind: live_part.kind,
                    lines_added,
                    lines_removed: 0,
                    diff: None,
                });
            }
            (Some(local_part), None) => {
                let lines_removed = comparable_local_text(local_part)
                    .map(|t| t.lines().count())
                    .unwrap_or(0);
                out.push(GitPartDiff {
                    path: path.to_string(),
                    kind: GitPartDiffKind::AddedInGit,
                    part_kind: local_part.kind,
                    lines_added: 0,
                    lines_removed,
                    diff: None,
                });
            }
            (None, None) => {}
        }
    }

    out
}

fn comparable_local_text(part: &LocalGitPart) -> Option<String> {
    if part.kind == PartKind::Binary {
        return None;
    }
    let text = part.text.as_deref()?;
    if matches!(part.kind, PartKind::Json | PartKind::Notebook)
        && let Some(json) = normalize_json_for_diff(text)
    {
        return Some(json);
    }
    Some(text.replace("\r\n", "\n"))
}

fn comparable_live_text(part: &DecodedPart) -> Option<String> {
    crate::definition::comparable_text(part)
}

fn count_diff_lines(ld: &LineDiff) -> (usize, usize) {
    match ld {
        LineDiff::Lines(lines) => {
            let mut added = 0;
            let mut removed = 0;
            for l in lines {
                match l {
                    DiffLine::Added(_) => added += 1,
                    DiffLine::Removed(_) => removed += 1,
                    DiffLine::Same(_) => {}
                }
            }
            (added, removed)
        }
        LineDiff::TooLarge { .. } => (0, 0),
    }
}

/// Exports a [`GitWorkspaceDiff`] as pretty-printed JSON.
pub fn git_diff_to_json(diff: &GitWorkspaceDiff) -> String {
    let items: Vec<Value> = diff
        .items
        .iter()
        .map(|item| {
            let parts: Vec<Value> = item
                .part_diffs
                .iter()
                .map(|p| {
                    let diff_json = match &p.diff {
                        Some(LineDiff::Lines(lines)) => json!({
                            "kind": "lines",
                            "lines": lines.iter().map(|l| match l {
                                DiffLine::Same(s) => format!(" {s}"),
                                DiffLine::Added(s) => format!("+{s}"),
                                DiffLine::Removed(s) => format!("-{s}"),
                            }).collect::<Vec<_>>()
                        }),
                        Some(LineDiff::TooLarge {
                            before_lines,
                            after_lines,
                        }) => json!({
                            "kind": "tooLarge",
                            "beforeLines": before_lines,
                            "afterLines": after_lines,
                        }),
                        None => Value::Null,
                    };
                    json!({
                        "path": p.path,
                        "kind": p.kind,
                        "partKind": format!("{:?}", p.part_kind),
                        "linesAdded": p.lines_added,
                        "linesRemoved": p.lines_removed,
                        "diff": diff_json,
                    })
                })
                .collect();
            json!({
                "displayName": item.display_name,
                "itemType": item.item_type.api_name(),
                "logicalId": item.logical_id,
                "liveKey": item.live_key,
                "localDir": item.local_dir,
                "pairBasis": item.pair_basis,
                "status": item.status,
                "conflictReason": item.conflict_reason,
                "partDiffs": parts,
            })
        })
        .collect();

    let root = json!({
        "summary": {
            "total": diff.items.len(),
            "inSync": diff.in_sync_count,
            "modified": diff.modified_count,
            "liveOnly": diff.live_only_count,
            "gitOnly": diff.git_only_count,
            "conflict": diff.conflict_count,
        },
        "items": items,
    });

    serde_json::to_string_pretty(&root).unwrap_or_else(|_| "{}".to_string())
}

/// Exports a [`GitWorkspaceDiff`] as a Markdown report with unified diff blocks.
pub fn git_diff_to_markdown(diff: &GitWorkspaceDiff) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# Live Workspace vs. Git Branch Diff\n");
    let _ = writeln!(
        out,
        "- **In Sync**: {} | **Modified**: {} | **Live Only**: {} | **Git Only**: {} | **Conflict**: {}\n",
        diff.in_sync_count,
        diff.modified_count,
        diff.live_only_count,
        diff.git_only_count,
        diff.conflict_count
    );

    let _ = writeln!(out, "## Item Summary\n");
    let _ = writeln!(out, "| Status | Type | Item | Local Dir | Changed Parts |");
    let _ = writeln!(out, "| --- | --- | --- | --- | ---: |");
    for item in &diff.items {
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} | {} |",
            item.status.label(),
            escape_md(item.item_type.api_name()),
            escape_md(&item.display_name),
            escape_md(item.local_dir.as_deref().unwrap_or("-")),
            item.part_diffs.len()
        );
    }

    for item in &diff.items {
        if item.part_diffs.is_empty() && item.conflict_reason.is_none() {
            continue;
        }
        let _ = writeln!(
            out,
            "\n## {} ({}) — {}\n",
            item.display_name,
            item.item_type.api_name(),
            item.status.label()
        );
        if let Some(reason) = &item.conflict_reason {
            let _ = writeln!(out, "> **Conflict**: {reason}\n");
        }
        for part in &item.part_diffs {
            let _ = writeln!(
                out,
                "### `{}` ({}, +{} / -{})\n",
                part.path,
                part.kind.label(),
                part.lines_added,
                part.lines_removed
            );
            if let Some(LineDiff::Lines(lines)) = &part.diff {
                let _ = writeln!(out, "```diff");
                for line in lines {
                    match line {
                        DiffLine::Same(s) => {
                            let _ = writeln!(out, " {s}");
                        }
                        DiffLine::Added(s) => {
                            let _ = writeln!(out, "+{s}");
                        }
                        DiffLine::Removed(s) => {
                            let _ = writeln!(out, "-{s}");
                        }
                    }
                }
                let _ = writeln!(out, "```");
            }
        }
    }

    out
}

fn escape_md(s: &str) -> String {
    s.replace('|', "\\|").replace('\n', " ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDirGuard(std::path::PathBuf);

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "sqlly_fabric_git_diff_{prefix}_{}_{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn decoded_text_part(path: &str, text: &str) -> DecodedPart {
        let bytes = text.as_bytes().to_vec();
        DecodedPart {
            path: path.to_string(),
            kind: part_kind(path, &bytes),
            sha256: sha256_hex(&bytes),
            bytes,
            text: Some(text.to_string()),
        }
    }

    #[test]
    fn reads_local_git_items_normalizing_crlf_and_diffs_against_live() {
        let tmp = TempDirGuard::new("full");
        let root = &tmp.0;

        // 1. Notebook item (modified in live, CRLF on disk).
        let nb_dir = root.join("src").join("nb_orders.Notebook");
        fs::create_dir_all(&nb_dir).unwrap();
        fs::write(
            nb_dir.join(".platform"),
            r#"{"metadata":{"type":"Notebook","displayName":"nb_orders"},"config":{"logicalId":"11111111-1111-1111-1111-111111111111"}}"#,
        )
        .unwrap();
        fs::write(
            nb_dir.join("notebook-content.py"),
            "# Fabric notebook\r\ndf = spark.table('bronze.orders')\r\ndf.write.saveAsTable('silver.orders')\r\n",
        )
        .unwrap();

        // 2. SemanticModel item with TMDL (in sync).
        let sm_dir = root.join("src").join("sm_sales.SemanticModel");
        fs::create_dir_all(sm_dir.join("definition").join("tables")).unwrap();
        fs::write(
            sm_dir.join(".platform"),
            r#"{"metadata":{"type":"SemanticModel","displayName":"sm_sales"},"config":{"logicalId":"22222222-2222-2222-2222-222222222222"}}"#,
        )
        .unwrap();
        fs::write(
            sm_dir.join("definition").join("tables").join("Sales.tmdl"),
            "table Sales\r\n\tmeasure Total = SUM(Sales[Amount])\r\n",
        )
        .unwrap();

        // 3. Git-only KQL queryset.
        let kql_dir = root.join("src").join("qs_telemetry.KQLQueryset");
        fs::create_dir_all(&kql_dir).unwrap();
        fs::write(
            kql_dir.join(".platform"),
            r#"{"metadata":{"type":"KQLQueryset","displayName":"qs_telemetry"},"config":{"logicalId":"33333333-3333-3333-3333-333333333333"}}"#,
        )
        .unwrap();
        fs::write(kql_dir.join("query.kql"), "Events | take 10\r\n").unwrap();

        let local = read_local_git_items(root).unwrap();
        assert_eq!(local.len(), 3);
        let nb_local = local
            .iter()
            .find(|i| i.display_name == "nb_orders")
            .unwrap();
        let py_part = nb_local
            .parts
            .iter()
            .find(|p| p.path == "notebook-content.py")
            .unwrap();
        assert!(!py_part.text.as_deref().unwrap().contains('\r'));

        let live = vec![
            LiveGitItem {
                key: ResourceKey {
                    workspace_id: "ws-1".into(),
                    item_id: "live-nb-1".into(),
                },
                display_name: "nb_orders".into(),
                item_type: ItemType::Notebook,
                definition: DecodedDefinition {
                    format: None,
                    parts: vec![
                        decoded_text_part(
                            ".platform",
                            r#"{"config":{"logicalId":"11111111-1111-1111-1111-111111111111"},"metadata":{"displayName":"nb_orders","type":"Notebook"}}"#,
                        ),
                        decoded_text_part(
                            "notebook-content.py",
                            "# Fabric notebook\ndf = spark.table('bronze.orders').filter('amount > 0')\ndf.write.saveAsTable('silver.orders')\n",
                        ),
                    ],
                    rejected: Vec::new(),
                },
            },
            LiveGitItem {
                key: ResourceKey {
                    workspace_id: "ws-1".into(),
                    item_id: "22222222-2222-2222-2222-222222222222".into(),
                },
                display_name: "sm_sales".into(),
                item_type: ItemType::SemanticModel,
                definition: DecodedDefinition {
                    format: None,
                    parts: vec![decoded_text_part(
                        "definition/tables/Sales.tmdl",
                        "table Sales\n\tmeasure Total = SUM(Sales[Amount])\n",
                    )],
                    rejected: Vec::new(),
                },
            },
            LiveGitItem {
                key: ResourceKey {
                    workspace_id: "ws-1".into(),
                    item_id: "live-only-pl".into(),
                },
                display_name: "pl_ad_hoc".into(),
                item_type: ItemType::DataPipeline,
                definition: DecodedDefinition::default(),
            },
        ];

        let diff = diff_workspace_vs_git(&live, &local, &[]);
        assert_eq!(diff.in_sync_count, 1);
        assert_eq!(diff.modified_count, 1);
        assert_eq!(diff.live_only_count, 1);
        assert_eq!(diff.git_only_count, 1);
        assert_eq!(diff.conflict_count, 0);

        let nb_diff = diff
            .items
            .iter()
            .find(|i| i.display_name == "nb_orders")
            .unwrap();
        assert_eq!(nb_diff.status, GitSyncStatus::Modified);
        assert_eq!(nb_diff.pair_basis, GitPairBasis::LogicalId);
        // `.platform` had different key ordering but same normalized JSON -> only notebook-content.py differs!
        assert_eq!(nb_diff.part_diffs.len(), 1);
        assert_eq!(nb_diff.part_diffs[0].path, "notebook-content.py");
        assert_eq!(nb_diff.part_diffs[0].lines_added, 1);
        assert_eq!(nb_diff.part_diffs[0].lines_removed, 1);

        let md = git_diff_to_markdown(&diff).replace("\r\n", "\n");
        assert!(md.contains("# Live Workspace vs. Git Branch Diff"));
        assert!(md.contains("```diff"));
        assert!(md.contains("+df = spark.table('bronze.orders').filter('amount > 0')"));

        let json_str = git_diff_to_json(&diff);
        let parsed: Value = serde_json::from_str(&json_str).unwrap();
        assert_eq!(parsed["summary"]["modified"], 1);
        assert_eq!(parsed["summary"]["inSync"], 1);
    }

    #[test]
    fn flags_conflicts_from_git_status_and_falls_back_to_type_and_name() {
        let tmp = TempDirGuard::new("conflict");
        let sql_dir = tmp.0.join("wh_query.Notebook");
        fs::create_dir_all(&sql_dir).unwrap();
        fs::write(
            sql_dir.join(".platform"),
            r#"{"metadata":{"type":"Notebook","displayName":"wh_query"}}"#,
        )
        .unwrap();
        fs::write(sql_dir.join("query.sql"), "SELECT 1;\n").unwrap();

        let local = read_local_git_items(&tmp.0).unwrap();
        let live = vec![LiveGitItem {
            key: ResourceKey {
                workspace_id: "ws-1".into(),
                item_id: "item-99".into(),
            },
            display_name: "wh_query".into(),
            item_type: ItemType::Notebook,
            definition: DecodedDefinition {
                format: None,
                parts: vec![decoded_text_part("query.sql", "SELECT 2;\n")],
                rejected: Vec::new(),
            },
        }];
        let status = vec![GitStatusEntry {
            logical_id: None,
            item_id: Some("item-99".into()),
            display_name: "wh_query".into(),
            item_type: "Notebook".into(),
            workspace_change: Some("Modified".into()),
            remote_change: Some("Modified".into()),
            conflict_type: Some("Conflict".into()),
        }];

        let diff = diff_workspace_vs_git(&live, &local, &status);
        assert_eq!(diff.conflict_count, 1);
        assert_eq!(diff.items[0].pair_basis, GitPairBasis::TypeAndName);
        assert_eq!(diff.items[0].status, GitSyncStatus::Conflict);
        assert!(diff.items[0].conflict_reason.is_some());
    }
}
