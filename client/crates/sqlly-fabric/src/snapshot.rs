//! Workspace Snapshot and Diff (FST-021). A snapshot is metadata plus
//! definition hashes and comparable text; never row data.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::definition::{DecodedDefinition, comparable_text};
use crate::model::{FactSource, Item, ItemType, ResourceKey};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DefinitionStatus {
    Captured,
    NotSupported,
    Denied(String),
    Failed(String),
    NotRequested,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotPart {
    pub path: String,
    pub sha256: String,
    pub size: usize,
    /// [`crate::definition::comparable_text`]; `None` for binary parts.
    pub text: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotItem {
    pub key: ResourceKey,
    pub item_type: ItemType,
    pub display_name: String,
    pub description: Option<String>,
    pub definition: DefinitionStatus,
    /// Sorted by path.
    pub parts: Vec<SnapshotPart>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    /// Short content hash (first 12 hex of SHA-256 over the canonical item list).
    pub id: String,
    pub label: String,
    pub captured_at: DateTime<Utc>,
    pub workspace_id: String,
    pub workspace_name: String,
    /// Sorted by item id.
    pub items: Vec<SnapshotItem>,
    /// False when the item listing was partial.
    pub complete: bool,
    /// Human-readable notes on what was left out and why.
    pub omissions: Vec<String>,
    pub source: FactSource,
    pub format_version: u32,
}

pub const SNAPSHOT_FORMAT_VERSION: u32 = 1;

pub fn snapshot_item(
    item: &Item,
    definition: DefinitionStatus,
    decoded: Option<&DecodedDefinition>,
) -> SnapshotItem {
    let mut parts: Vec<SnapshotPart> = decoded
        .map(|d| {
            d.parts
                .iter()
                .map(|p| SnapshotPart {
                    path: p.path.clone(),
                    sha256: p.sha256.clone(),
                    size: p.bytes.len(),
                    text: comparable_text(p),
                })
                .collect()
        })
        .unwrap_or_default();
    parts.sort_by(|a, b| a.path.cmp(&b.path));
    SnapshotItem {
        key: item.key.clone(),
        item_type: item.item_type.clone(),
        display_name: item.display_name.clone(),
        description: item.description.clone(),
        definition,
        parts,
    }
}

/// Builds a snapshot, sorting items/parts and computing `id`.
#[allow(clippy::too_many_arguments)]
pub fn build_snapshot(
    label: impl Into<String>,
    captured_at: DateTime<Utc>,
    workspace_id: impl Into<String>,
    workspace_name: impl Into<String>,
    items: Vec<SnapshotItem>,
    complete: bool,
    omissions: Vec<String>,
    source: FactSource,
) -> Snapshot {
    let mut items = items;
    for item in &mut items {
        item.parts.sort_by(|a, b| a.path.cmp(&b.path));
    }
    items.sort_by(|a, b| {
        (&a.key.item_id, &a.key.workspace_id).cmp(&(&b.key.item_id, &b.key.workspace_id))
    });
    let canonical = serde_json::to_vec(&items).unwrap_or_default();
    let mut id = sha256_hex(&canonical);
    id.truncate(12);
    Snapshot {
        id,
        label: label.into(),
        captured_at,
        workspace_id: workspace_id.into(),
        workspace_name: workspace_name.into(),
        items,
        complete,
        omissions,
        source,
        format_version: SNAPSHOT_FORMAT_VERSION,
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    use std::fmt::Write;
    sha2::Sha256::digest(bytes)
        .iter()
        .fold(String::with_capacity(64), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiffLine {
    Same(String),
    Added(String),
    Removed(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LineDiff {
    Lines(Vec<DiffLine>),
    /// Either side had more than the line budget; only hashes are compared.
    TooLarge {
        before_lines: usize,
        after_lines: usize,
    },
}

/// LCS line diff (CRLF-insensitive). `max_lines` caps each side.
///
/// Lines shared at the start and the end are set aside first, so the usual
/// small edit in a large file costs almost nothing. What is left is diffed
/// in linear space (Hirschberg), never with a lines-by-lines table. Within
/// a changed run the removed lines come before the added ones.
pub fn line_diff(before: &str, after: &str, max_lines: usize) -> LineDiff {
    let unix = |s| -> Cow<'_, str> {
        if str::contains(s, "\r\n") {
            Cow::Owned(s.replace("\r\n", "\n"))
        } else {
            Cow::Borrowed(s)
        }
    };
    let (before, after) = (unix(before), unix(after));
    let a: Vec<&str> = before.lines().collect();
    let b: Vec<&str> = after.lines().collect();
    if a.len() > max_lines || b.len() > max_lines {
        return LineDiff::TooLarge {
            before_lines: a.len(),
            after_lines: b.len(),
        };
    }
    let prefix = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let suffix = a[prefix..]
        .iter()
        .rev()
        .zip(b[prefix..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let same = |l: &&str| DiffLine::Same(l.to_string());
    let mut out = Vec::with_capacity(a.len() + b.len() - prefix - suffix);
    out.extend(a[..prefix].iter().map(same));
    diff_changed_region(
        &a[prefix..a.len() - suffix],
        &b[prefix..b.len() - suffix],
        &mut out,
    );
    out.extend(a[a.len() - suffix..].iter().map(same));
    LineDiff::Lines(out)
}

/// One step of an edit script, as an index into the Before or After lines.
#[derive(Clone, Copy)]
enum EditOp {
    Same(usize),
    Removed(usize),
    Added(usize),
}

/// Diffs the lines left between the common prefix and suffix.
fn diff_changed_region(a: &[&str], b: &[&str], out: &mut Vec<DiffLine>) {
    let removed = |l: &&str| DiffLine::Removed(l.to_string());
    let added = |l: &&str| DiffLine::Added(l.to_string());
    if a.is_empty() || b.is_empty() {
        out.extend(a.iter().map(removed));
        out.extend(b.iter().map(added));
        return;
    }
    // Each distinct line becomes a number, so the passes below compare
    // integers, not text.
    fn number<'l>(lines: &[&'l str], ids: &mut HashMap<&'l str, u32>) -> Vec<u32> {
        lines
            .iter()
            .map(|line| {
                let next = ids.len() as u32;
                *ids.entry(*line).or_insert(next)
            })
            .collect()
    }
    let mut ids: HashMap<&str, u32> = HashMap::new();
    let a_ids = number(a, &mut ids);
    let b_ids = number(b, &mut ids);
    let mut ops = Vec::with_capacity(a.len() + b.len());
    edit_script(&a_ids, &b_ids, 0, 0, &mut ops);
    // Within a changed run: every removed line, then every added one.
    let mut pending_added = Vec::new();
    for op in ops {
        match op {
            EditOp::Same(i) => {
                out.append(&mut pending_added);
                out.push(DiffLine::Same(a[i].to_string()));
            }
            EditOp::Removed(i) => out.push(removed(&a[i])),
            EditOp::Added(j) => pending_added.push(added(&b[j])),
        }
    }
    out.append(&mut pending_added);
}

/// `row[j]` = LCS length of all of `a` and the first `j` items of `b`,
/// keeping two rows only.
fn lcs_row<'x>(
    a: impl Iterator<Item = &'x u32>,
    b: impl Iterator<Item = &'x u32> + Clone,
    b_len: usize,
) -> Vec<u32> {
    let mut prev = vec![0u32; b_len + 1];
    let mut cur = vec![0u32; b_len + 1];
    for x in a {
        for (j, y) in b.clone().enumerate() {
            cur[j + 1] = if x == y {
                prev[j] + 1
            } else {
                prev[j + 1].max(cur[j])
            };
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev
}

/// Hirschberg's algorithm: a longest-common-subsequence edit script of `a`
/// into `b` in space linear in their lengths. `a0`/`b0` are the slices'
/// offsets in the whole region, so the ops index the region.
fn edit_script(a: &[u32], b: &[u32], a0: usize, b0: usize, ops: &mut Vec<EditOp>) {
    if a.is_empty() {
        ops.extend((0..b.len()).map(|j| EditOp::Added(b0 + j)));
        return;
    }
    if b.is_empty() {
        ops.extend((0..a.len()).map(|i| EditOp::Removed(a0 + i)));
        return;
    }
    if let [only] = a {
        match b.iter().position(|y| y == only) {
            Some(at) => {
                ops.extend((0..at).map(|j| EditOp::Added(b0 + j)));
                ops.push(EditOp::Same(a0));
                ops.extend((at + 1..b.len()).map(|j| EditOp::Added(b0 + j)));
            }
            None => {
                ops.push(EditOp::Removed(a0));
                ops.extend((0..b.len()).map(|j| EditOp::Added(b0 + j)));
            }
        }
        return;
    }
    // Split `a` in half and find where `b` splits to match: the point
    // where the LCS of the two left halves plus that of the two right
    // halves is largest.
    let mid = a.len() / 2;
    let m = b.len();
    let left = lcs_row(a[..mid].iter(), b.iter(), m);
    let right = lcs_row(a[mid..].iter().rev(), b.iter().rev(), m);
    let split = (0..=m)
        .max_by_key(|&k| (left[k] + right[m - k], std::cmp::Reverse(k)))
        .unwrap_or(0);
    edit_script(&a[..mid], &b[..split], a0, b0, ops);
    edit_script(&a[mid..], &b[split..], a0 + mid, b0 + split, ops);
}

/// For each line, the index of the line it replaced or was replaced by: a
/// run of Removed lines directly followed by a run of Added lines pairs up
/// in order (the i-th removed with the i-th added). Lines without a partner
/// (Same, or the surplus of the longer run) get `None`.
pub fn pair_changed_lines(lines: &[DiffLine]) -> Vec<Option<usize>> {
    let mut partner = vec![None; lines.len()];
    let mut i = 0;
    while i < lines.len() {
        if !matches!(lines[i], DiffLine::Removed(_)) {
            i += 1;
            continue;
        }
        let removed_start = i;
        while i < lines.len() && matches!(lines[i], DiffLine::Removed(_)) {
            i += 1;
        }
        let added_start = i;
        while i < lines.len() && matches!(lines[i], DiffLine::Added(_)) {
            i += 1;
        }
        let pairs = (added_start - removed_start).min(i - added_start);
        for k in 0..pairs {
            partner[removed_start + k] = Some(added_start + k);
            partner[added_start + k] = Some(removed_start + k);
        }
    }
    partner
}

/// The part of a changed line that actually changed: byte ranges in
/// `before` and `after` left once the common prefix and suffix are removed
/// (always on character boundaries). `None` when the lines are equal, or when
/// nothing is shared so the whole line changed.
pub fn changed_span(
    before: &str,
    after: &str,
) -> Option<(std::ops::Range<usize>, std::ops::Range<usize>)> {
    if before == after {
        return None;
    }
    let prefix: usize = before
        .chars()
        .zip(after.chars())
        .take_while(|(a, b)| a == b)
        .map(|(a, _)| a.len_utf8())
        .sum();
    let (b_rest, a_rest) = (&before[prefix..], &after[prefix..]);
    let suffix: usize = b_rest
        .chars()
        .rev()
        .zip(a_rest.chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(a, _)| a.len_utf8())
        .sum();
    if prefix == 0 && suffix == 0 {
        return None;
    }
    Some((prefix..before.len() - suffix, prefix..after.len() - suffix))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PartChangeKind {
    Added,
    Removed,
    Modified,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartChange {
    pub path: String,
    pub kind: PartChangeKind,
    /// `None` for binary parts (hash differs only).
    pub diff: Option<LineDiff>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ItemChange {
    Added,
    Removed,
    /// Same stable id, different display name (definition may also differ).
    Renamed,
    Modified,
    /// Definition was captured before but is denied/failed now (or vice
    /// versa): shown as inaccessible, never as deleted.
    Inaccessible,
    /// The definition was read in one snapshot only (not requested, or not
    /// supported, in the other) and nothing else differs. Whether the
    /// definition changed is not known, so this is never `Unchanged`.
    NotCompared,
    Unchanged,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MatchBasis {
    StableId,
    /// Different workspaces: paired by type + display name. A candidate,
    /// labeled as such in the UI.
    NameAndTypeCandidate,
    /// Different workspaces in one deployment pipeline: paired by the
    /// pipeline's own source/target item links. Declared, not a guess.
    DeploymentPipeline,
    Unmatched,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ItemDiff {
    pub before: Option<ResourceKey>,
    pub after: Option<ResourceKey>,
    pub item_type: ItemType,
    pub before_name: Option<String>,
    pub after_name: Option<String>,
    pub change: ItemChange,
    pub basis: MatchBasis,
    /// `(field, before, after)` for description/type changes.
    pub metadata_changes: Vec<(String, String, String)>,
    pub parts: Vec<PartChange>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotDiff {
    /// Changed items first in order Removed, Added, Renamed, Modified,
    /// Inaccessible, NotCompared, then Unchanged; within a group by display
    /// name.
    pub items: Vec<ItemDiff>,
    pub same_workspace: bool,
    /// Either snapshot was partial: removals may be listing gaps.
    pub partial: bool,
}

impl SnapshotDiff {
    pub fn count(&self, change: ItemChange) -> usize {
        self.items.iter().filter(|d| d.change == change).count()
    }
}

fn is_blocked(status: &DefinitionStatus) -> bool {
    matches!(
        status,
        DefinitionStatus::Denied(_) | DefinitionStatus::Failed(_)
    )
}

/// One side's part for a comparison, borrowed. `text` is owned only when
/// the caller had to rewrite it first (a stage comparison maps item IDs).
pub(crate) struct PartView<'a> {
    pub path: &'a str,
    pub sha256: &'a str,
    pub text: Option<Cow<'a, str>>,
}

impl<'a> From<&'a SnapshotPart> for PartView<'a> {
    fn from(part: &'a SnapshotPart) -> Self {
        Self {
            path: &part.path,
            sha256: &part.sha256,
            text: part.text.as_deref().map(Cow::Borrowed),
        }
    }
}

fn part_changes(before: &SnapshotItem, after: &SnapshotItem, max_lines: usize) -> Vec<PartChange> {
    fn views(item: &SnapshotItem) -> Vec<PartView<'_>> {
        item.parts.iter().map(PartView::from).collect()
    }
    part_changes_between(&views(before), &views(after), max_lines)
}

/// Parts added, removed or modified between two sides, by path. Nothing is
/// copied to find them; the first part wins when a side repeats a path.
pub(crate) fn part_changes_between(
    before: &[PartView<'_>],
    after: &[PartView<'_>],
    max_lines: usize,
) -> Vec<PartChange> {
    fn by_path<'p>(parts: &[PartView<'p>]) -> BTreeMap<&'p str, usize> {
        let mut map = BTreeMap::new();
        for (i, p) in parts.iter().enumerate() {
            map.entry(p.path).or_insert(i);
        }
        map
    }
    let (before_at, after_at) = (by_path(before), by_path(after));
    let paths: BTreeSet<&str> = before_at.keys().chain(after_at.keys()).copied().collect();
    paths
        .into_iter()
        .filter_map(|path| {
            let b = before_at.get(path).map(|&i| &before[i]);
            let a = after_at.get(path).map(|&i| &after[i]);
            let (kind, diff) = match (b, a) {
                (None, Some(a)) => (
                    PartChangeKind::Added,
                    a.text.as_deref().map(|t| line_diff("", t, max_lines)),
                ),
                (Some(b), None) => (
                    PartChangeKind::Removed,
                    b.text.as_deref().map(|t| line_diff(t, "", max_lines)),
                ),
                (Some(b), Some(a)) => match (b.text.as_deref(), a.text.as_deref()) {
                    // Comparable text is normalized, so equal text wins over a hash change.
                    (Some(bt), Some(at)) if bt == at => return None,
                    (Some(bt), Some(at)) => {
                        (PartChangeKind::Modified, Some(line_diff(bt, at, max_lines)))
                    }
                    _ if b.sha256 == a.sha256 => return None,
                    _ => (PartChangeKind::Modified, None),
                },
                (None, None) => return None,
            };
            Some(PartChange {
                path: path.to_string(),
                kind,
                diff,
            })
        })
        .collect()
}

fn pair_diff(
    before: &SnapshotItem,
    after: &SnapshotItem,
    basis: MatchBasis,
    max_lines: usize,
) -> ItemDiff {
    let mut metadata_changes = Vec::new();
    if before.item_type != after.item_type {
        metadata_changes.push((
            "type".to_string(),
            before.item_type.api_name().to_string(),
            after.item_type.api_name().to_string(),
        ));
    }
    if before.description != after.description {
        metadata_changes.push((
            "description".to_string(),
            before.description.clone().unwrap_or_default(),
            after.description.clone().unwrap_or_default(),
        ));
    }
    let before_captured = before.definition == DefinitionStatus::Captured;
    let after_captured = after.definition == DefinitionStatus::Captured;
    let inaccessible = (before_captured && is_blocked(&after.definition))
        || (after_captured && is_blocked(&before.definition));
    // Parts are comparable only when both sides captured (or neither did).
    let parts = if !inaccessible && before_captured == after_captured {
        part_changes(before, after, max_lines)
    } else {
        Vec::new()
    };
    let change = if inaccessible {
        ItemChange::Inaccessible
    } else if basis == MatchBasis::StableId && before.display_name != after.display_name {
        ItemChange::Renamed
    } else if !parts.is_empty() || !metadata_changes.is_empty() {
        ItemChange::Modified
    } else if before_captured != after_captured {
        // One side has a definition and the other was never read: the
        // parts were not compared, so "unchanged" would be a guess.
        ItemChange::NotCompared
    } else {
        ItemChange::Unchanged
    };
    ItemDiff {
        before: Some(before.key.clone()),
        after: Some(after.key.clone()),
        item_type: after.item_type.clone(),
        before_name: Some(before.display_name.clone()),
        after_name: Some(after.display_name.clone()),
        change,
        basis,
        metadata_changes,
        parts,
    }
}

fn unmatched(item: &SnapshotItem, removed: bool) -> ItemDiff {
    let (key, name) = (Some(item.key.clone()), Some(item.display_name.clone()));
    ItemDiff {
        before: if removed { key.clone() } else { None },
        after: if removed { None } else { key },
        item_type: item.item_type.clone(),
        before_name: if removed { name.clone() } else { None },
        after_name: if removed { None } else { name },
        change: if removed {
            ItemChange::Removed
        } else {
            ItemChange::Added
        },
        basis: MatchBasis::Unmatched,
        metadata_changes: Vec::new(),
        parts: Vec::new(),
    }
}

fn change_rank(change: ItemChange) -> u8 {
    match change {
        ItemChange::Removed => 0,
        ItemChange::Added => 1,
        ItemChange::Renamed => 2,
        ItemChange::Modified => 3,
        ItemChange::Inaccessible => 4,
        ItemChange::NotCompared => 5,
        ItemChange::Unchanged => 6,
    }
}

fn display_name(d: &ItemDiff) -> &str {
    d.after_name
        .as_deref()
        .or(d.before_name.as_deref())
        .unwrap_or("")
}

/// Same workspace id → pair by item id. Different workspaces → pair by
/// (type, display name case-insensitive) as candidates.
pub fn diff(before: &Snapshot, after: &Snapshot, max_diff_lines: usize) -> SnapshotDiff {
    diff_paired(
        before,
        after,
        max_diff_lines,
        &std::collections::BTreeMap::new(),
    )
}

/// [`diff`] with declared pairs for snapshots of different workspaces:
/// `pairs` maps a Before item id to its After item id (lowercase), as a
/// deployment pipeline reports them. Declared pairs are matched first and
/// marked [`MatchBasis::DeploymentPipeline`]; the rest fall back to the
/// type and name candidate match.
pub fn diff_paired(
    before: &Snapshot,
    after: &Snapshot,
    max_diff_lines: usize,
    pairs: &std::collections::BTreeMap<String, String>,
) -> SnapshotDiff {
    let same_workspace = before.workspace_id == after.workspace_id;
    let match_key = |item: &SnapshotItem| -> String {
        if same_workspace {
            item.key.item_id.clone()
        } else {
            format!(
                "{}\u{0}{}",
                item.item_type.api_name(),
                item.display_name.to_lowercase()
            )
        }
    };
    let basis = if same_workspace {
        MatchBasis::StableId
    } else {
        MatchBasis::NameAndTypeCandidate
    };

    // After items by what they are matched on, in snapshot order, so each
    // Before item finds its partner with one lookup.
    let index = |key_of: &dyn Fn(&SnapshotItem) -> String| {
        let mut map: HashMap<String, VecDeque<usize>> = HashMap::new();
        for (ai, a) in after.items.iter().enumerate() {
            map.entry(key_of(a)).or_default().push_back(ai);
        }
        map
    };
    // The first After item under `key` not paired yet.
    let take = |map: &mut HashMap<String, VecDeque<usize>>, key: &str, used: &[bool]| {
        let queue = map.get_mut(key)?;
        while let Some(ai) = queue.pop_front() {
            if !used[ai] {
                return Some(ai);
            }
        }
        None
    };

    let mut after_used = vec![false; after.items.len()];
    let mut items = Vec::new();
    let mut before_done = vec![false; before.items.len()];
    if !same_workspace && !pairs.is_empty() {
        let mut by_id = index(&|a| a.key.item_id.to_ascii_lowercase());
        for (bi, b) in before.items.iter().enumerate() {
            let Some(target) = pairs.get(&b.key.item_id.to_ascii_lowercase()) else {
                continue;
            };
            if let Some(ai) = take(&mut by_id, &target.to_ascii_lowercase(), &after_used) {
                after_used[ai] = true;
                before_done[bi] = true;
                items.push(pair_diff(
                    b,
                    &after.items[ai],
                    MatchBasis::DeploymentPipeline,
                    max_diff_lines,
                ));
            }
        }
    }
    let mut by_key = index(&match_key);
    for (bi, b) in before.items.iter().enumerate() {
        if before_done[bi] {
            continue;
        }
        match take(&mut by_key, &match_key(b), &after_used) {
            Some(ai) => {
                after_used[ai] = true;
                items.push(pair_diff(b, &after.items[ai], basis, max_diff_lines));
            }
            None => items.push(unmatched(b, true)),
        }
    }
    for (ai, a) in after.items.iter().enumerate() {
        if !after_used[ai] {
            items.push(unmatched(a, false));
        }
    }
    items.sort_by(|x, y| {
        change_rank(x.change)
            .cmp(&change_rank(y.change))
            .then_with(|| {
                display_name(x)
                    .to_lowercase()
                    .cmp(&display_name(y).to_lowercase())
            })
            .then_with(|| display_name(x).cmp(display_name(y)))
            .then_with(|| x.after.cmp(&y.after).then_with(|| x.before.cmp(&y.before)))
    });
    SnapshotDiff {
        items,
        same_workspace,
        partial: !before.complete || !after.complete,
    }
}

fn md_escape(s: &str) -> String {
    s.replace('|', "\\|").replace(['\r', '\n'], " ")
}

fn change_label(change: ItemChange) -> &'static str {
    match change {
        ItemChange::Removed => "Removed",
        ItemChange::Added => "Added",
        ItemChange::Renamed => "Renamed",
        ItemChange::Modified => "Modified",
        ItemChange::Inaccessible => "No access",
        ItemChange::NotCompared => "Not compared",
        ItemChange::Unchanged => "Unchanged",
    }
}

/// Git-friendly Markdown change report: header with both snapshot labels,
/// times (UTC, RFC 3339), completeness, counts, then one section per changed
/// item with a fenced `diff` block per modified text part.
pub fn markdown_report(before: &Snapshot, after: &Snapshot, diff: &SnapshotDiff) -> String {
    use std::fmt::Write;
    let time = |t: &DateTime<Utc>| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let complete = |s: &Snapshot| {
        if s.complete {
            "yes"
        } else {
            "no (partial listing)"
        }
    };
    let mut md = String::new();
    let _ = writeln!(md, "# Fabric workspace snapshot diff\n");
    let _ = writeln!(md, "| | Before | After |");
    let _ = writeln!(md, "|---|---|---|");
    let _ = writeln!(
        md,
        "| Snapshot | {} | {} |",
        md_escape(&before.label),
        md_escape(&after.label)
    );
    let _ = writeln!(md, "| Id | `{}` | `{}` |", before.id, after.id);
    let _ = writeln!(
        md,
        "| Workspace | {} (`{}`) | {} (`{}`) |",
        md_escape(&before.workspace_name),
        before.workspace_id,
        md_escape(&after.workspace_name),
        after.workspace_id
    );
    let _ = writeln!(
        md,
        "| Captured (UTC) | {} | {} |",
        time(&before.captured_at),
        time(&after.captured_at)
    );
    let _ = writeln!(
        md,
        "| Complete | {} | {} |",
        complete(before),
        complete(after)
    );
    let _ = writeln!(
        md,
        "| Items | {} | {} |\n",
        before.items.len(),
        after.items.len()
    );

    let counts = [
        ItemChange::Removed,
        ItemChange::Added,
        ItemChange::Renamed,
        ItemChange::Modified,
        ItemChange::Inaccessible,
        ItemChange::NotCompared,
        ItemChange::Unchanged,
    ]
    .map(|c| format!("{} {}", change_label(c), diff.count(c)))
    .join(", ");
    let _ = writeln!(md, "Changes: {counts}\n");
    if diff.partial {
        let _ = writeln!(
            md,
            "> At least one snapshot is partial: removals may be gaps in the listing.\n"
        );
    }
    if !diff.same_workspace {
        let by_pipeline = diff
            .items
            .iter()
            .any(|d| d.basis == MatchBasis::DeploymentPipeline);
        let _ = writeln!(
            md,
            "{}",
            if by_pipeline {
                "> Different workspaces in one deployment pipeline: items are paired by the pipeline; any other pair is by type and name, a candidate.\n"
            } else {
                "> Different workspaces: items are paired by type and name as candidates.\n"
            }
        );
    }
    for (label, snap) in [("Before", before), ("After", after)] {
        for note in &snap.omissions {
            let _ = writeln!(md, "- {label} omitted: {}", md_escape(note));
        }
    }
    if before
        .omissions
        .iter()
        .chain(&after.omissions)
        .next()
        .is_some()
    {
        md.push('\n');
    }

    for d in diff
        .items
        .iter()
        .filter(|d| d.change != ItemChange::Unchanged)
    {
        let name = match (&d.before_name, &d.after_name) {
            (Some(b), Some(a)) if b != a => format!("{b} → {a}"),
            _ => display_name(d).to_string(),
        };
        let _ = writeln!(
            md,
            "## {}: {} ({})\n",
            change_label(d.change),
            name,
            d.item_type.api_name()
        );
        if d.basis == MatchBasis::NameAndTypeCandidate {
            let _ = writeln!(md, "Matched by type and name (candidate).\n");
        }
        if d.basis == MatchBasis::DeploymentPipeline {
            let _ = writeln!(md, "Paired by deployment pipeline.\n");
        }
        if d.change == ItemChange::Inaccessible {
            let _ = writeln!(
                md,
                "Definition is not readable in one snapshot; the item still exists.\n"
            );
        }
        if d.change == ItemChange::NotCompared {
            let _ = writeln!(
                md,
                "Definition was read in only one snapshot, so it was not compared; it may have changed.\n"
            );
        }
        for (field, b, a) in &d.metadata_changes {
            let _ = writeln!(md, "- {field}: `{}` → `{}`", md_escape(b), md_escape(a));
        }
        for p in &d.parts {
            let kind = match p.kind {
                PartChangeKind::Added => "added",
                PartChangeKind::Removed => "removed",
                PartChangeKind::Modified => "modified",
            };
            match &p.diff {
                None => {
                    let _ = writeln!(md, "- `{}`: {kind} (binary, hash differs)", p.path);
                }
                Some(LineDiff::TooLarge {
                    before_lines,
                    after_lines,
                }) => {
                    let _ = writeln!(
                        md,
                        "- `{}`: {kind} (too large to diff: {before_lines} → {after_lines} lines; hash differs)",
                        p.path
                    );
                }
                Some(LineDiff::Lines(lines)) => {
                    let _ = writeln!(md, "- `{}`: {kind}\n", p.path);
                    let _ = writeln!(md, "```diff");
                    for line in lines {
                        let _ = match line {
                            DiffLine::Same(l) => writeln!(md, " {l}"),
                            DiffLine::Added(l) => writeln!(md, "+{l}"),
                            DiffLine::Removed(l) => writeln!(md, "-{l}"),
                        };
                    }
                    let _ = writeln!(md, "```\n");
                }
            }
        }
        if !md.ends_with("\n\n") {
            md.push('\n');
        }
    }
    md
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::{DecodedPart, PartKind};
    use chrono::TimeZone;

    const WS: &str = "ws-1";

    #[test]
    fn replaced_lines_pair_in_order_and_extras_stand_alone() {
        use DiffLine::*;
        let lines = vec![
            Same("a".into()),
            Removed("b".into()),
            Removed("c".into()),
            Added("B".into()),
            Same("d".into()),
            Added("e".into()),
            Removed("f".into()),
        ];
        assert_eq!(
            pair_changed_lines(&lines),
            vec![None, Some(3), None, Some(1), None, None, None]
        );
    }

    #[test]
    fn changed_span_trims_the_shared_prefix_and_suffix() {
        let before = r#"  "q": "SELECT a FROM silver.orders","#;
        let after = r#"  "q": "SELECT a FROM silver.orders WHERE x = 1","#;
        let (b, a) = changed_span(before, after).expect("span");
        assert_eq!(&before[b], "");
        assert_eq!(&after[a], " WHERE x = 1");

        let (b, a) = changed_span("total = 10;", "total = 25;").unwrap();
        assert_eq!((&"total = 10;"[b], &"total = 25;"[a]), ("10", "25"));

        // Multi-byte characters stay whole.
        let (b, a) = changed_span("naïve → x", "naïve → y").unwrap();
        assert_eq!((&"naïve → x"[b], &"naïve → y"[a]), ("x", "y"));

        assert_eq!(changed_span("same", "same"), None);
        assert_eq!(changed_span("abc", "xyz"), None, "nothing shared");
    }

    #[test]
    fn changed_span_never_overlaps_when_one_line_extends_the_other() {
        // "aa" -> "aaa": prefix eats both, suffix must not reuse them.
        let (b, a) = changed_span("aa", "aaa").unwrap();
        assert_eq!((b, a), (2..2, 2..3));
    }

    fn when(day: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 4, day, 8, 30, 0).unwrap()
    }

    fn text_part(path: &str, text: &str) -> SnapshotPart {
        SnapshotPart {
            path: path.into(),
            sha256: sha256_hex(text.as_bytes()),
            size: text.len(),
            text: Some(text.into()),
        }
    }

    fn binary_part(path: &str, bytes: &[u8]) -> SnapshotPart {
        SnapshotPart {
            path: path.into(),
            sha256: sha256_hex(bytes),
            size: bytes.len(),
            text: None,
        }
    }

    fn item(
        ws: &str,
        id: &str,
        ty: ItemType,
        name: &str,
        parts: Vec<SnapshotPart>,
    ) -> SnapshotItem {
        SnapshotItem {
            key: ResourceKey {
                workspace_id: ws.into(),
                item_id: id.into(),
            },
            item_type: ty,
            display_name: name.into(),
            description: None,
            definition: DefinitionStatus::Captured,
            parts,
        }
    }

    fn snap(label: &str, ws: &str, items: Vec<SnapshotItem>) -> Snapshot {
        build_snapshot(
            label,
            when(1),
            ws,
            "Sales [Dev]",
            items,
            true,
            vec![],
            FactSource::FabricRest,
        )
    }

    fn only(d: &SnapshotDiff) -> &ItemDiff {
        assert_eq!(d.items.len(), 1, "{d:#?}");
        &d.items[0]
    }

    fn lines(diff: &Option<LineDiff>) -> &[DiffLine] {
        match diff {
            Some(LineDiff::Lines(l)) => l,
            other => panic!("expected lines, got {other:?}"),
        }
    }

    #[test]
    fn snapshot_item_uses_decoded_parts_sorted_by_path() {
        let decoded_part = |path: &str, kind: PartKind, bytes: &[u8]| DecodedPart {
            path: path.into(),
            kind,
            bytes: bytes.to_vec(),
            sha256: sha256_hex(bytes),
            text: (kind != PartKind::Binary).then(|| String::from_utf8(bytes.to_vec()).unwrap()),
        };
        let def = DecodedDefinition {
            format: None,
            parts: vec![
                decoded_part("z.sql", PartKind::Sql, b"select 1\r\n"),
                decoded_part("a.bin", PartKind::Binary, &[0, 159, 1]),
            ],
            rejected: vec![],
        };
        let src = Item {
            key: ResourceKey {
                workspace_id: WS.into(),
                item_id: "i1".into(),
            },
            item_type: ItemType::Notebook,
            display_name: "Load".into(),
            description: Some("nightly".into()),
            folder_id: None,
        };
        let s = snapshot_item(&src, DefinitionStatus::Captured, Some(&def));
        assert_eq!(
            s.parts.iter().map(|p| p.path.as_str()).collect::<Vec<_>>(),
            ["a.bin", "z.sql"]
        );
        assert_eq!(s.parts[0].text, None);
        assert_eq!(s.parts[0].size, 3);
        assert_eq!(s.parts[1].text.as_deref(), Some("select 1\n"));
        assert_eq!(s.parts[1].sha256, sha256_hex(b"select 1\r\n"));
        assert_eq!(s.description.as_deref(), Some("nightly"));

        let none = snapshot_item(&src, DefinitionStatus::Denied("403".into()), None);
        assert!(none.parts.is_empty());
        assert_eq!(none.definition, DefinitionStatus::Denied("403".into()));
    }

    #[test]
    fn snapshot_id_is_stable_regardless_of_input_order() {
        let a = item(
            WS,
            "a",
            ItemType::Notebook,
            "A",
            vec![text_part("2.py", "x"), text_part("1.py", "y")],
        );
        let b = item(WS, "b", ItemType::Report, "B", vec![]);
        let s1 = snap("one", WS, vec![a.clone(), b.clone()]);
        let mut a_rev = a.clone();
        a_rev.parts.reverse();
        let s2 = build_snapshot(
            "two",
            when(9),
            WS,
            "other",
            vec![b, a_rev],
            false,
            vec![],
            FactSource::SampleData,
        );
        assert_eq!(s1.id, s2.id);
        assert_eq!(s1.id.len(), 12);
        assert!(s1.id.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(s1.items[0].key.item_id, "a");
        assert_eq!(s1.items[0].parts[0].path, "1.py");
        assert_eq!(s1.format_version, SNAPSHOT_FORMAT_VERSION);

        let changed = snap(
            "one",
            WS,
            vec![item(WS, "a", ItemType::Notebook, "A2", vec![])],
        );
        assert_ne!(changed.id, s1.id);
    }

    #[test]
    fn snapshot_serde_round_trip() {
        let mut it = item(
            WS,
            "a",
            ItemType::Other("Reflex".into()),
            "A",
            vec![text_part("p.json", "{}\n")],
        );
        it.definition = DefinitionStatus::Failed("timeout".into());
        let s = build_snapshot(
            "lbl",
            when(3),
            WS,
            "Sales",
            vec![it],
            false,
            vec!["page cap".into()],
            FactSource::FabricRest,
        );
        let json = serde_json::to_string(&s).unwrap();
        let back: Snapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn line_diff_lcs_and_crlf() {
        let d = line_diff("a\r\nb\r\nc\r\n", "a\nx\nc\n", 100);
        assert_eq!(
            d,
            LineDiff::Lines(vec![
                DiffLine::Same("a".into()),
                DiffLine::Removed("b".into()),
                DiffLine::Added("x".into()),
                DiffLine::Same("c".into()),
            ])
        );
        assert_eq!(
            line_diff("same\r\n", "same\n", 10),
            LineDiff::Lines(vec![DiffLine::Same("same".into())])
        );
        assert_eq!(
            line_diff("", "new\n", 10),
            LineDiff::Lines(vec![DiffLine::Added("new".into())])
        );
    }

    /// LCS length by the plain table, as a reference for the linear-space diff.
    fn reference_lcs(a: &[&str], b: &[&str]) -> usize {
        let mut t = vec![vec![0usize; b.len() + 1]; a.len() + 1];
        for i in 0..a.len() {
            for j in 0..b.len() {
                t[i + 1][j + 1] = if a[i] == b[j] {
                    t[i][j] + 1
                } else {
                    t[i][j + 1].max(t[i + 1][j])
                };
            }
        }
        t[a.len()][b.len()]
    }

    fn diff_lines(before: &str, after: &str) -> Vec<DiffLine> {
        match line_diff(before, after, usize::MAX) {
            LineDiff::Lines(l) => l,
            other => panic!("expected lines, got {other:?}"),
        }
    }

    #[test]
    fn line_diff_is_a_longest_common_subsequence_on_many_shapes() {
        // A small fixed generator: the same texts on every run.
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = |bound: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % bound
        };
        for round in 0..300 {
            // Few distinct lines, so repeats and ties are common.
            let alphabet = 2 + round % 5;
            let mut text = |max_len: u64| -> String {
                (0..next(max_len))
                    .map(|_| format!("line {}\n", next(alphabet)))
                    .collect()
            };
            let (before, after) = (text(24), text(24));
            let (a, b): (Vec<&str>, Vec<&str>) =
                (before.lines().collect(), after.lines().collect());
            let lines = diff_lines(&before, &after);

            // It replays to both sides, in order.
            let side = |keep_removed: bool| -> Vec<&str> {
                lines
                    .iter()
                    .filter_map(|l| match l {
                        DiffLine::Same(s) => Some(s.as_str()),
                        DiffLine::Removed(s) if keep_removed => Some(s.as_str()),
                        DiffLine::Added(s) if !keep_removed => Some(s.as_str()),
                        _ => None,
                    })
                    .collect()
            };
            assert_eq!(side(true), a, "before, round {round}");
            assert_eq!(side(false), b, "after, round {round}");
            // It keeps as many lines as any diff can.
            let same = lines
                .iter()
                .filter(|l| matches!(l, DiffLine::Same(_)))
                .count();
            assert_eq!(same, reference_lcs(&a, &b), "round {round}: {lines:?}");
            // A removed line never follows an added one within a change.
            assert!(
                !lines
                    .windows(2)
                    .any(|w| matches!(w, [DiffLine::Added(_), DiffLine::Removed(_)])),
                "round {round}: {lines:?}"
            );
        }
    }

    #[test]
    fn line_diff_of_a_small_edit_in_a_large_file_reports_only_the_edit() {
        let before: String = (0..3999).map(|i| format!("row {i}\n")).collect();
        let after = before
            .replace("row 2000\n", "row two thousand\nrow 2000.5\n")
            .replace('\n', "\r\n");
        let lines = diff_lines(&before, &after);
        let changed: Vec<&DiffLine> = lines
            .iter()
            .filter(|l| !matches!(l, DiffLine::Same(_)))
            .collect();
        assert_eq!(
            changed,
            vec![
                &DiffLine::Removed("row 2000".into()),
                &DiffLine::Added("row two thousand".into()),
                &DiffLine::Added("row 2000.5".into()),
            ]
        );
        assert_eq!(lines.len(), 4001);
    }

    #[test]
    fn line_diff_at_the_line_budget_with_nothing_in_common_completes() {
        // 4000 lines a side and no shared line: the case that used to need
        // a 4001 x 4001 table. One shared line in the middle keeps it from
        // being trimmed away as prefix or suffix.
        let side = |tag: &str| -> String {
            (0..4000)
                .map(|i| {
                    if i == 1234 {
                        "shared\n".to_string()
                    } else {
                        format!("{tag} {i}\n")
                    }
                })
                .collect()
        };
        let lines = match line_diff(&side("old"), &side("new"), 4000) {
            LineDiff::Lines(l) => l,
            other => panic!("expected lines, got {other:?}"),
        };
        assert_eq!(lines.len(), 3999 + 3999 + 1);
        assert_eq!(
            lines
                .iter()
                .filter(|l| matches!(l, DiffLine::Same(_)))
                .collect::<Vec<_>>(),
            vec![&DiffLine::Same("shared".into())]
        );
    }

    #[test]
    fn a_definition_read_on_one_side_only_is_not_compared() {
        let captured = item(
            WS,
            "p1",
            ItemType::DataPipeline,
            "Load",
            vec![text_part("pipeline-content.json", "{\"v\":1}\n")],
        );
        let unread = |status: DefinitionStatus| SnapshotItem {
            definition: status,
            parts: Vec::new(),
            ..captured.clone()
        };
        for status in [
            DefinitionStatus::NotRequested,
            DefinitionStatus::NotSupported,
        ] {
            // Either direction: the pipeline may have changed, so it is
            // never counted as unchanged.
            for (before, after) in [
                (captured.clone(), unread(status.clone())),
                (unread(status.clone()), captured.clone()),
            ] {
                let (b, a) = (snap("b", WS, vec![before]), snap("a", WS, vec![after]));
                let d = diff(&b, &a, 100);
                assert_eq!(only(&d).change, ItemChange::NotCompared, "{status:?}");
                assert!(only(&d).parts.is_empty());
                assert_eq!(d.count(ItemChange::Unchanged), 0);
                let md = markdown_report(&b, &a, &d);
                assert!(md.contains("Not compared 1, Unchanged 0"), "{md}");
                assert!(md.contains("## Not compared: Load (DataPipeline)"), "{md}");
                assert!(md.contains("it was not compared"), "{md}");
            }
        }
        // Neither side read: nothing to compare on either, as before.
        let d = diff(
            &snap("b", WS, vec![unread(DefinitionStatus::NotSupported)]),
            &snap("a", WS, vec![unread(DefinitionStatus::NotSupported)]),
            100,
        );
        assert_eq!(only(&d).change, ItemChange::Unchanged);
        // A rename is still a rename, and sorts ahead of "not compared".
        let renamed = SnapshotItem {
            display_name: "Load v2".into(),
            ..unread(DefinitionStatus::NotRequested)
        };
        let d = diff(
            &snap("b", WS, vec![captured.clone()]),
            &snap("a", WS, vec![renamed]),
            100,
        );
        assert_eq!(only(&d).change, ItemChange::Renamed);
        assert!(change_rank(ItemChange::Inaccessible) < change_rank(ItemChange::NotCompared));
        assert!(change_rank(ItemChange::NotCompared) < change_rank(ItemChange::Unchanged));
    }

    #[test]
    fn parts_are_matched_by_path_whatever_their_order() {
        let before = item(
            WS,
            "n1",
            ItemType::Notebook,
            "N",
            vec![
                text_part("b.py", "two\n"),
                text_part("a.py", "one\n"),
                binary_part("img.png", &[1, 2, 3]),
            ],
        );
        let mut after = before.clone();
        after.parts.reverse();
        after.parts[1] = text_part("a.py", "one\nmore\n");
        // A repeated path: the first one counts.
        after.parts.push(text_part("b.py", "ignored\n"));
        let changes = part_changes(&before, &after, 100);
        assert_eq!(changes.len(), 1, "{changes:?}");
        assert_eq!(
            (changes[0].path.as_str(), changes[0].kind),
            ("a.py", PartChangeKind::Modified)
        );
        assert_eq!(
            lines(&changes[0].diff),
            &[DiffLine::Same("one".into()), DiffLine::Added("more".into())]
        );
    }

    #[test]
    fn same_named_items_across_workspaces_pair_one_to_one_in_order() {
        let named = |ws: &str, id: &str, text: &str| {
            item(
                ws,
                id,
                ItemType::Notebook,
                "Load",
                vec![text_part("n.py", text)],
            )
        };
        let before = snap(
            "b",
            "ws-dev",
            vec![named("ws-dev", "d1", "1\n"), named("ws-dev", "d2", "2\n")],
        );
        let after = snap(
            "a",
            "ws-test",
            vec![
                named("ws-test", "t1", "1\n"),
                named("ws-test", "t2", "2\n"),
                named("ws-test", "t3", "3\n"),
            ],
        );
        let d = diff(&before, &after, 100);
        let pairs: Vec<(Option<&str>, Option<&str>, ItemChange)> = d
            .items
            .iter()
            .map(|i| {
                (
                    i.before.as_ref().map(|k| k.item_id.as_str()),
                    i.after.as_ref().map(|k| k.item_id.as_str()),
                    i.change,
                )
            })
            .collect();
        assert_eq!(
            pairs,
            vec![
                (None, Some("t3"), ItemChange::Added),
                (Some("d1"), Some("t1"), ItemChange::Unchanged),
                (Some("d2"), Some("t2"), ItemChange::Unchanged),
            ]
        );
        // A declared pair takes its target first; the rest still pair by name.
        let declared = BTreeMap::from([("d1".to_string(), "T2".to_string())]);
        let d = diff_paired(&before, &after, 100, &declared);
        let basis_of = |before_id: &str| {
            d.items
                .iter()
                .find(|i| i.before.as_ref().is_some_and(|k| k.item_id == before_id))
                .map(|i| (i.after.as_ref().unwrap().item_id.as_str(), i.basis))
        };
        assert_eq!(basis_of("d1"), Some(("t2", MatchBasis::DeploymentPipeline)));
        assert_eq!(
            basis_of("d2"),
            Some(("t1", MatchBasis::NameAndTypeCandidate))
        );
    }

    #[test]
    fn line_diff_respects_budget() {
        let big = "l\n".repeat(11);
        assert_eq!(
            line_diff(&big, "x", 10),
            LineDiff::TooLarge {
                before_lines: 11,
                after_lines: 1
            }
        );
        assert_eq!(
            line_diff("x", &big, 10),
            LineDiff::TooLarge {
                before_lines: 1,
                after_lines: 11
            }
        );
        assert!(matches!(
            line_diff(&"l\n".repeat(10), "x", 10),
            LineDiff::Lines(_)
        ));
    }

    #[test]
    fn rename_in_same_workspace_pairs_by_id() {
        let before = snap(
            "b",
            WS,
            vec![item(WS, "n1", ItemType::Notebook, "Load", vec![])],
        );
        let after = snap(
            "a",
            WS,
            vec![item(WS, "n1", ItemType::Notebook, "Load v2", vec![])],
        );
        let d = diff(&before, &after, 100);
        assert!(d.same_workspace);
        let it = only(&d);
        assert_eq!(it.change, ItemChange::Renamed);
        assert_eq!(it.basis, MatchBasis::StableId);
        assert_eq!(it.before_name.as_deref(), Some("Load"));
        assert_eq!(it.after_name.as_deref(), Some("Load v2"));
    }

    #[test]
    fn same_name_new_id_is_removed_plus_added() {
        let before = snap(
            "b",
            WS,
            vec![item(WS, "n1", ItemType::Notebook, "Load", vec![])],
        );
        let after = snap(
            "a",
            WS,
            vec![item(WS, "n2", ItemType::Notebook, "Load", vec![])],
        );
        let d = diff(&before, &after, 100);
        assert_eq!(
            d.items.iter().map(|i| i.change).collect::<Vec<_>>(),
            [ItemChange::Removed, ItemChange::Added]
        );
        assert!(d.items.iter().all(|i| i.basis == MatchBasis::Unmatched));
        assert_eq!(d.count(ItemChange::Removed), 1);
    }

    #[test]
    fn pipeline_pairs_beat_name_candidates_across_workspaces() {
        let before = snap(
            "dev",
            "ws-dev",
            vec![
                item("ws-dev", "d1", ItemType::Report, "Sales", vec![]),
                item("ws-dev", "d2", ItemType::Report, "Orders", vec![]),
            ],
        );
        let after = snap(
            "prod",
            "ws-prod",
            vec![
                item("ws-prod", "p1", ItemType::Report, "Sales (old)", vec![]),
                item("ws-prod", "p9", ItemType::Report, "Sales", vec![]),
                item("ws-prod", "p2", ItemType::Report, "Orders", vec![]),
            ],
        );
        let pairs = std::collections::BTreeMap::from([("d1".to_string(), "p1".to_string())]);
        let d = diff_paired(&before, &after, 100, &pairs);
        let sales = d
            .items
            .iter()
            .find(|i| i.before.as_ref().is_some_and(|k| k.item_id == "d1"))
            .unwrap();
        assert_eq!(sales.basis, MatchBasis::DeploymentPipeline);
        assert_eq!(sales.after.as_ref().unwrap().item_id, "p1");
        let orders = d
            .items
            .iter()
            .find(|i| i.before.as_ref().is_some_and(|k| k.item_id == "d2"))
            .unwrap();
        assert_eq!(orders.basis, MatchBasis::NameAndTypeCandidate);
        assert_eq!(d.count(ItemChange::Added), 1, "p9 is unpaired");
        let md = markdown_report(&before, &after, &d);
        assert!(md.contains("Different workspaces in one deployment pipeline"));
    }

    #[test]
    fn cross_workspace_pairs_by_type_and_name_as_candidates() {
        let before = snap(
            "dev",
            "ws-dev",
            vec![
                item(
                    "ws-dev",
                    "d1",
                    ItemType::Notebook,
                    "Load",
                    vec![text_part("n.py", "a\n")],
                ),
                item("ws-dev", "d2", ItemType::Report, "Load", vec![]),
            ],
        );
        let after = snap(
            "prod",
            "ws-prod",
            vec![
                item(
                    "ws-prod",
                    "p1",
                    ItemType::Notebook,
                    "LOAD",
                    vec![text_part("n.py", "b\n")],
                ),
                item("ws-prod", "p2", ItemType::DataPipeline, "Load", vec![]),
            ],
        );
        let d = diff(&before, &after, 100);
        assert!(!d.same_workspace);
        let paired = d
            .items
            .iter()
            .find(|i| i.before.is_some() && i.after.is_some())
            .unwrap();
        assert_eq!(paired.basis, MatchBasis::NameAndTypeCandidate);
        assert_eq!(paired.change, ItemChange::Modified);
        assert_eq!(paired.after.as_ref().unwrap().item_id, "p1");
        assert_eq!(d.count(ItemChange::Removed), 1);
        assert_eq!(d.count(ItemChange::Added), 1);
    }

    #[test]
    fn denied_definition_is_inaccessible_never_removed() {
        let before = snap(
            "b",
            WS,
            vec![item(
                WS,
                "n1",
                ItemType::Notebook,
                "Load",
                vec![text_part("n.py", "x\n")],
            )],
        );
        for status in [
            DefinitionStatus::Denied("403".into()),
            DefinitionStatus::Failed("500".into()),
        ] {
            let mut now = item(WS, "n1", ItemType::Notebook, "Load", vec![]);
            now.definition = status;
            let after = snap("a", WS, vec![now]);
            let d = diff(&before, &after, 100);
            let it = only(&d);
            assert_eq!(it.change, ItemChange::Inaccessible);
            assert!(it.parts.is_empty(), "parts must not read as removed");
            // And the reverse direction.
            let back = diff(&after, &before, 100);
            assert_eq!(only(&back).change, ItemChange::Inaccessible);
        }
    }

    #[test]
    fn normalized_json_is_unchanged_but_array_reorder_is_modified() {
        // Comparable text arrives already normalized; only the raw hash differs.
        let mut b = text_part("item.json", "{\n  \"a\": 1,\n  \"b\": [1, 2]\n}\n");
        b.sha256 = "raw-hash-1".into();
        let mut a = b.clone();
        a.sha256 = "raw-hash-2".into();
        let before = snap(
            "b",
            WS,
            vec![item(WS, "p", ItemType::DataPipeline, "P", vec![b.clone()])],
        );
        let after = snap(
            "a",
            WS,
            vec![item(WS, "p", ItemType::DataPipeline, "P", vec![a])],
        );
        assert_eq!(
            only(&diff(&before, &after, 100)).change,
            ItemChange::Unchanged
        );

        let reordered = text_part("item.json", "{\n  \"a\": 1,\n  \"b\": [2, 1]\n}\n");
        let after = snap(
            "a",
            WS,
            vec![item(WS, "p", ItemType::DataPipeline, "P", vec![reordered])],
        );
        let d = diff(&before, &after, 100);
        let it = only(&d);
        assert_eq!(it.change, ItemChange::Modified);
        assert_eq!(it.parts[0].kind, PartChangeKind::Modified);
        let l = lines(&it.parts[0].diff);
        assert!(l.contains(&DiffLine::Removed("  \"b\": [1, 2]".into())));
        assert!(l.contains(&DiffLine::Added("  \"b\": [2, 1]".into())));
    }

    #[test]
    fn binary_hash_change_has_no_line_diff() {
        let before = snap(
            "b",
            WS,
            vec![item(
                WS,
                "r",
                ItemType::Report,
                "R",
                vec![binary_part("img.png", &[1, 2])],
            )],
        );
        let after = snap(
            "a",
            WS,
            vec![item(
                WS,
                "r",
                ItemType::Report,
                "R",
                vec![binary_part("img.png", &[1, 3])],
            )],
        );
        let it = only(&diff(&before, &after, 100)).clone();
        assert_eq!(it.change, ItemChange::Modified);
        assert_eq!(
            it.parts,
            vec![PartChange {
                path: "img.png".into(),
                kind: PartChangeKind::Modified,
                diff: None
            }]
        );

        let same = diff(&before, &before, 100);
        assert_eq!(only(&same).change, ItemChange::Unchanged);
    }

    #[test]
    fn large_text_part_reports_too_large() {
        let before = snap(
            "b",
            WS,
            vec![item(
                WS,
                "n",
                ItemType::Notebook,
                "N",
                vec![text_part("n.py", &"a\n".repeat(50))],
            )],
        );
        let after = snap(
            "a",
            WS,
            vec![item(
                WS,
                "n",
                ItemType::Notebook,
                "N",
                vec![text_part("n.py", &"b\n".repeat(50))],
            )],
        );
        let it = only(&diff(&before, &after, 10)).clone();
        assert_eq!(
            it.parts[0].diff,
            Some(LineDiff::TooLarge {
                before_lines: 50,
                after_lines: 50
            })
        );
    }

    #[test]
    fn part_added_removed_and_metadata_changes() {
        let mut b = item(
            WS,
            "n",
            ItemType::Notebook,
            "N",
            vec![text_part("old.py", "o\n"), text_part("keep.py", "k\n")],
        );
        b.description = Some("before".into());
        let mut a = item(
            WS,
            "n",
            ItemType::Notebook,
            "N",
            vec![text_part("keep.py", "k\n"), text_part("new.py", "n\n")],
        );
        a.description = None;
        let d = diff(&snap("b", WS, vec![b]), &snap("a", WS, vec![a]), 100);
        let it = only(&d);
        assert_eq!(it.change, ItemChange::Modified);
        assert_eq!(
            it.metadata_changes,
            vec![("description".into(), "before".into(), String::new())]
        );
        let kinds: Vec<(&str, PartChangeKind)> =
            it.parts.iter().map(|p| (p.path.as_str(), p.kind)).collect();
        assert_eq!(
            kinds,
            [
                ("new.py", PartChangeKind::Added),
                ("old.py", PartChangeKind::Removed)
            ]
        );
        assert_eq!(lines(&it.parts[0].diff), [DiffLine::Added("n".into())]);
    }

    #[test]
    fn ordering_groups_then_names_and_partial_flag() {
        let mut before = snap(
            "b",
            WS,
            vec![
                item(WS, "1", ItemType::Notebook, "zeta", vec![]),
                item(WS, "2", ItemType::Notebook, "Gone", vec![]),
                item(WS, "3", ItemType::Notebook, "old", vec![]),
                item(
                    WS,
                    "4",
                    ItemType::Notebook,
                    "beta",
                    vec![text_part("a", "1")],
                ),
                item(
                    WS,
                    "5",
                    ItemType::Notebook,
                    "alpha",
                    vec![text_part("a", "1")],
                ),
            ],
        );
        // Denied in both snapshots: nothing comparable, so Unchanged.
        before.items[0].definition = DefinitionStatus::Denied("no".into());
        let mut after_items = vec![
            item(WS, "1", ItemType::Notebook, "zeta", vec![]),
            item(WS, "3", ItemType::Notebook, "new", vec![]),
            item(
                WS,
                "4",
                ItemType::Notebook,
                "beta",
                vec![text_part("a", "2")],
            ),
            item(
                WS,
                "5",
                ItemType::Notebook,
                "alpha",
                vec![text_part("a", "2")],
            ),
            item(WS, "6", ItemType::Notebook, "Fresh", vec![]),
        ];
        after_items[0].definition = DefinitionStatus::Denied("no".into());
        let mut after = snap("a", WS, after_items);
        after.complete = false;
        let d = diff(&before, &after, 100);
        let order: Vec<(ItemChange, &str)> = d
            .items
            .iter()
            .map(|i| (i.change, display_name(i)))
            .collect();
        assert_eq!(
            order,
            [
                (ItemChange::Removed, "Gone"),
                (ItemChange::Added, "Fresh"),
                (ItemChange::Renamed, "new"),
                (ItemChange::Modified, "alpha"),
                (ItemChange::Modified, "beta"),
                (ItemChange::Unchanged, "zeta"),
            ]
        );
        assert!(d.partial);
        // Captured with no parts → Denied is still inaccessible.
        let mut b2 = before.clone();
        b2.items[0].definition = DefinitionStatus::Captured;
        let d2 = diff(&b2, &after, 100);
        assert_eq!(d2.items.last().unwrap().change, ItemChange::Inaccessible);
    }

    #[test]
    fn markdown_report_contents() {
        let before = snap(
            "Monday",
            WS,
            vec![
                item(
                    WS,
                    "n",
                    ItemType::Notebook,
                    "Load",
                    vec![text_part("n.py", "a\nb\n"), binary_part("x.bin", &[1])],
                ),
                item(WS, "u", ItemType::Report, "Same", vec![]),
            ],
        );
        let mut after = build_snapshot(
            "Tuesday",
            when(2),
            WS,
            "Sales [Dev]",
            vec![
                item(
                    WS,
                    "n",
                    ItemType::Notebook,
                    "Load",
                    vec![text_part("n.py", "a\r\nc\r\n"), binary_part("x.bin", &[2])],
                ),
                item(WS, "u", ItemType::Report, "Same", vec![]),
            ],
            false,
            vec!["2 workspaces failed to list".into()],
            FactSource::FabricRest,
        );
        after.label = "Tue | late".into();
        let d = diff(&before, &after, 100);
        let md = markdown_report(&before, &after, &d).replace("\r\n", "\n");
        assert!(md.contains("Monday"));
        assert!(md.contains("Tue \\| late"));
        assert!(md.contains("2026-04-01T08:30:00Z"));
        assert!(md.contains("2026-04-02T08:30:00Z"));
        assert!(md.contains("no (partial listing)"));
        assert!(md.contains("Modified 1"));
        assert!(md.contains("Unchanged 1"));
        assert!(md.contains("removals may be gaps"));
        assert!(md.contains("2 workspaces failed to list"));
        assert!(md.contains("## Modified: Load (Notebook)"));
        assert!(md.contains("```diff\n a\n-b\n+c\n```"));
        assert!(md.contains("`x.bin`: modified (binary, hash differs)"));
        assert!(!md.contains("## Unchanged"));
    }
}
