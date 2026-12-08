//! Pure line diff shared by Compare with Current (the query history panel),
//! Schema Compare and Compare Cells. UI-free and engine-free, so it builds
//! for every target, including the browser.

/// Input bound for [`diff_lines`]: each side is truncated to this many lines
/// before diffing (documents here are SQL scripts, typically tiny).
pub const DIFF_LINE_CAP: usize = 20_000;

/// When the unmatched middle (after common prefix/suffix trimming) is larger
/// than this many DP cells, the exact LCS is skipped and the middle is
/// reported as a whole-block replace. Keeps worst-case memory/time bounded.
const DIFF_DP_CELL_BUDGET: usize = 4_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffKind {
    Same,
    Added,
    Removed,
}

/// One line of a computed diff, in presentation order (removed lines precede
/// the added lines that replace them).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: DiffKind,
    pub text: String,
}

/// A computed line diff plus whether either input was truncated at the cap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineDiff {
    pub lines: Vec<DiffLine>,
    pub truncated: bool,
}

/// Line diff of `old` → `new` (LCS-based), capped at [`DIFF_LINE_CAP`] lines
/// per side. Use [`diff_lines_capped`] when the caller needs the truncation
/// flag.
#[allow(dead_code)] // the history panel's tests use the uncapped form
pub fn diff_lines(old: &str, new: &str) -> Vec<DiffLine> {
    diff_lines_capped(old, new, DIFF_LINE_CAP).lines
}

/// [`diff_lines`] with an explicit per-side line cap; `truncated` reports
/// whether either input exceeded it (the diff then covers only the first
/// `cap` lines of each side).
pub fn diff_lines_capped(old: &str, new: &str, cap: usize) -> LineDiff {
    let mut old_lines: Vec<&str> = old.lines().collect();
    let mut new_lines: Vec<&str> = new.lines().collect();
    let truncated = old_lines.len() > cap || new_lines.len() > cap;
    old_lines.truncate(cap);
    new_lines.truncate(cap);

    // Trim the common prefix and suffix first: typical edits touch a small
    // region, so the quadratic LCS only ever sees the changed middle.
    let mut prefix = 0;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < old_lines.len() - prefix
        && suffix < new_lines.len() - prefix
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let same = |text: &&str| DiffLine {
        kind: DiffKind::Same,
        text: (*text).to_string(),
    };
    let mut lines: Vec<DiffLine> = Vec::new();
    lines.extend(old_lines[..prefix].iter().map(same));
    lines.extend(diff_middle(
        &old_lines[prefix..old_lines.len() - suffix],
        &new_lines[prefix..new_lines.len() - suffix],
    ));
    lines.extend(old_lines[old_lines.len() - suffix..].iter().map(same));
    LineDiff { lines, truncated }
}

/// Diff the fully-unmatched middle: exact LCS when it fits the DP budget,
/// whole-block replace otherwise. Removed lines are emitted before the added
/// lines that replace them.
fn diff_middle(old: &[&str], new: &[&str]) -> Vec<DiffLine> {
    let line = |kind: DiffKind| {
        move |text: &&str| DiffLine {
            kind,
            text: (*text).to_string(),
        }
    };
    if old.is_empty() || new.is_empty() || old.len().saturating_mul(new.len()) > DIFF_DP_CELL_BUDGET
    {
        let mut lines: Vec<DiffLine> = old.iter().map(line(DiffKind::Removed)).collect();
        lines.extend(new.iter().map(line(DiffKind::Added)));
        return lines;
    }

    // LCS lengths, table[i][j] = LCS of old[i..] and new[j..].
    let (n, m) = (old.len(), new.len());
    let width = m + 1;
    let mut table = vec![0u32; (n + 1) * width];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            table[i * width + j] = if old[i] == new[j] {
                table[(i + 1) * width + j + 1] + 1
            } else {
                table[(i + 1) * width + j].max(table[i * width + j + 1])
            };
        }
    }

    let mut lines = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if old[i] == new[j] {
            lines.push(DiffLine {
                kind: DiffKind::Same,
                text: old[i].to_string(),
            });
            i += 1;
            j += 1;
        } else if table[(i + 1) * width + j] >= table[i * width + j + 1] {
            lines.push(DiffLine {
                kind: DiffKind::Removed,
                text: old[i].to_string(),
            });
            i += 1;
        } else {
            lines.push(DiffLine {
                kind: DiffKind::Added,
                text: new[j].to_string(),
            });
            j += 1;
        }
    }
    lines.extend(old[i..].iter().map(line(DiffKind::Removed)));
    lines.extend(new[j..].iter().map(line(DiffKind::Added)));
    lines
}
