//! What-if stage diff: replaces one stage of the debugged statement with a
//! candidate, builds paired original / candidate requests that share the
//! same options (frozen time, timeout), and diffs the two row samples as
//! multisets, optionally matched by key columns.

use std::collections::BTreeMap;

use super::debug_plan::{
    ApprovalReason, DebugPlan, PlanRefusal, Refusal, RequestMode, RequestOptions,
};
use super::debug_plan::{build_stage_request, plan_debug};
use super::lexer::{TokenKind, lex};
use super::queries::queries;
use super::tokens::bracket_delta;

/// Rows kept per list of a [`RowDiff`] by default.
pub const DEFAULT_DIFF_CAP: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForkError {
    Plan(PlanRefusal),
    StageOutOfRange,
    /// The candidate holds no operator.
    Empty,
    /// The candidate splits into more than one top-level stage.
    MultipleStages,
    /// The candidate contains `;`.
    Semicolon,
    /// The candidate is (or contains) a management command.
    ManagementCommand,
    /// An unterminated string or an unrecognized character.
    Unlexable,
    /// Unbalanced brackets, which would swallow the stages after it.
    Unbalanced,
}

/// The script with stage `stage_index` of `plan` replaced by
/// `candidate_stage_text` (a leading `|` is accepted and dropped). The rest
/// of the script is byte-identical.
pub fn fork_stage(
    src: &str,
    plan: &DebugPlan,
    stage_index: usize,
    candidate_stage_text: &str,
) -> Result<String, ForkError> {
    if let Some(r) = plan.refusal {
        return Err(ForkError::Plan(r));
    }
    let stage = plan
        .stages
        .get(stage_index)
        .ok_or(ForkError::StageOutOfRange)?;
    if src.get(stage.start..stage.end).is_none() {
        return Err(ForkError::StageOutOfRange);
    }
    let toks = lex(candidate_stage_text);
    let mut sig = toks.iter().filter(|t| !t.kind.is_trivia()).peekable();
    let mut body_start = 0;
    if let Some(first) = sig.peek()
        && first.kind == TokenKind::Pipe
        && stage_index > 0
    {
        body_start = first.end;
        sig.next();
    }
    let sig: Vec<_> = sig.collect();
    let Some(first) = sig.first() else {
        return Err(ForkError::Empty);
    };
    if toks.iter().any(|t| t.kind == TokenKind::Unknown) {
        return Err(ForkError::Unlexable);
    }
    if first.kind == TokenKind::Dot {
        return Err(ForkError::ManagementCommand);
    }
    // Unlike a depth-0 search this must notice a stray closer, so the depth
    // is not clamped: a candidate that closes a bracket it never opened
    // would end a subquery of the surrounding statement.
    let mut depth = 0i32;
    for t in &sig {
        depth += bracket_delta(t.kind);
        if depth < 0 {
            return Err(ForkError::Unbalanced);
        }
        match t.kind {
            TokenKind::Semicolon => return Err(ForkError::Semicolon),
            TokenKind::Pipe if depth == 0 => return Err(ForkError::MultipleStages),
            _ => {}
        }
    }
    if depth != 0 {
        return Err(ForkError::Unbalanced);
    }
    let mut body = candidate_stage_text[body_start..].trim().to_string();
    // A trailing comment would swallow whatever follows on the line.
    if toks
        .iter()
        .rfind(|t| t.kind != TokenKind::Whitespace)
        .is_some_and(|t| t.kind == TokenKind::Comment)
    {
        body.push('\n');
    }
    let mut out = String::with_capacity(src.len() + body.len());
    out.push_str(&src[..stage.start]);
    out.push_str(&body);
    out.push_str(&src[stage.end..]);
    // Re-plan: the fork must keep the same statement and stage count.
    let forked = plan_debug(&out, stage.start);
    if forked.refusal == Some(PlanRefusal::ManagementCommand) {
        return Err(ForkError::ManagementCommand);
    }
    // A blank line in the candidate would end the query there.
    if forked.statement_index != plan.statement_index
        || forked.stages.len() != plan.stages.len()
        || queries(&out).len() != queries(src).len()
    {
        return Err(ForkError::MultipleStages);
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompareError {
    Original(Refusal),
    Candidate(Refusal),
    /// The candidate script no longer has the stage.
    CandidateShape,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestPair {
    pub mode: RequestMode,
    pub original: String,
    pub candidate: String,
}

/// Original and candidate requests for `stage_index`, one pair per mode,
/// built with the same options so both run against the same frozen time.
///
/// `opts.approved` is the approval the user gave for the reasons the two
/// stages name in their `eligibility`. It does not stretch to anything else
/// the candidate reads: a candidate with a further approval reason the
/// original does not share is refused with that reason. Callers that track
/// approvals per reason use [`compare_requests_approved`].
pub fn compare_requests(
    src: &str,
    plan: &DebugPlan,
    stage_index: usize,
    candidate_script: &str,
    modes: &[RequestMode],
    opts: &RequestOptions,
) -> Result<Vec<RequestPair>, CompareError> {
    compare_with(src, plan, stage_index, candidate_script, modes, opts, None)
}

/// [`compare_requests`] with approvals named reason by reason:
/// `opts.approved` is ignored, and each side is built only when every reason
/// its request needs approval for is in `approved`. The first reason that is
/// not comes back as `NeedsApproval`, so a prompt can name exactly it.
pub fn compare_requests_approved(
    src: &str,
    plan: &DebugPlan,
    stage_index: usize,
    candidate_script: &str,
    modes: &[RequestMode],
    opts: &RequestOptions,
    approved: &[ApprovalReason],
) -> Result<Vec<RequestPair>, CompareError> {
    compare_with(
        src,
        plan,
        stage_index,
        candidate_script,
        modes,
        opts,
        Some(approved),
    )
}

fn compare_with(
    src: &str,
    plan: &DebugPlan,
    stage_index: usize,
    candidate_script: &str,
    modes: &[RequestMode],
    opts: &RequestOptions,
    approved: Option<&[ApprovalReason]>,
) -> Result<Vec<RequestPair>, CompareError> {
    let stage = plan
        .stages
        .get(stage_index)
        .ok_or(CompareError::Original(Refusal::StageOutOfRange))?;
    let candidate_plan = plan_debug(candidate_script, stage.start);
    if candidate_plan.refusal.is_none()
        && (candidate_plan.statement_index != plan.statement_index
            || candidate_plan.stages.len() != plan.stages.len())
    {
        return Err(CompareError::CandidateShape);
    }
    let original_reasons = stage.approvals.as_slice();
    let candidate_reasons = candidate_plan
        .stages
        .get(stage_index)
        .map_or(&[][..], |s| s.approvals.as_slice());
    let mut original_opts = opts.clone();
    let mut candidate_opts = opts.clone();
    match approved {
        Some(approved) => {
            if let Some(r) = original_reasons.iter().find(|r| !approved.contains(r)) {
                return Err(CompareError::Original(Refusal::NeedsApproval(r.clone())));
            }
            if let Some(r) = candidate_reasons.iter().find(|r| !approved.contains(r)) {
                return Err(CompareError::Candidate(Refusal::NeedsApproval(r.clone())));
            }
            original_opts.approved = true;
            candidate_opts.approved = true;
        }
        None if opts.approved => {
            // The approval was given for the reason each stage names (its
            // first). Anything further that only the candidate reads was
            // never shown to the user.
            if let Some(r) = candidate_reasons
                .iter()
                .skip(1)
                .find(|r| !original_reasons.contains(r))
            {
                return Err(CompareError::Candidate(Refusal::NeedsApproval(r.clone())));
            }
        }
        None => {}
    }
    modes
        .iter()
        .map(|&mode| {
            let original = build_stage_request(plan, src, stage_index, mode, &original_opts)
                .map_err(CompareError::Original)?;
            let candidate = build_stage_request(
                &candidate_plan,
                candidate_script,
                stage_index,
                mode,
                &candidate_opts,
            )
            .map_err(CompareError::Candidate)?;
            Ok(RequestPair {
                mode,
                original,
                candidate,
            })
        })
        .collect()
}

/// Sampled row-multiset difference between an original and a candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowDiff<T> {
    /// Rows only in the candidate.
    pub added: Vec<Vec<T>>,
    /// Rows only in the original.
    pub removed: Vec<Vec<T>>,
    /// With keys: rows whose key matched but other values differ
    /// (original, candidate).
    pub changed: Vec<(Vec<T>, Vec<T>)>,
    pub unchanged_count: usize,
    /// A list hit the cap; its counts below are exact, the rows are not all kept.
    pub truncated: bool,
    pub added_count: usize,
    pub removed_count: usize,
    pub changed_count: usize,
}

impl<T> Default for RowDiff<T> {
    fn default() -> Self {
        RowDiff {
            added: Vec::new(),
            removed: Vec::new(),
            changed: Vec::new(),
            unchanged_count: 0,
            truncated: false,
            added_count: 0,
            removed_count: 0,
            changed_count: 0,
        }
    }
}

impl<T: Clone> RowDiff<T> {
    fn add(&mut self, row: &[T], cap: usize) {
        self.added_count += 1;
        if self.added.len() < cap {
            self.added.push(row.to_vec());
        } else {
            self.truncated = true;
        }
    }

    fn remove(&mut self, row: &[T], cap: usize) {
        self.removed_count += 1;
        if self.removed.len() < cap {
            self.removed.push(row.to_vec());
        } else {
            self.truncated = true;
        }
    }

    fn change(&mut self, a: &[T], b: &[T], cap: usize) {
        self.changed_count += 1;
        if self.changed.len() < cap {
            self.changed.push((a.to_vec(), b.to_vec()));
        } else {
            self.truncated = true;
        }
    }
}

/// Multiset diff of two row samples. Without keys, rows match on their full
/// value; with `key_cols`, rows group by key, identical rows match first and
/// the remaining rows of a shared key pair up in order as changed. Output is
/// sorted (by key, then row) so it is deterministic; each list keeps at most
/// `cap` rows.
pub fn multiset_diff<T: Ord + Clone>(
    original: &[Vec<T>],
    candidate: &[Vec<T>],
    key_cols: Option<&[usize]>,
    cap: usize,
) -> RowDiff<T> {
    let mut diff = RowDiff::default();
    let key_of = |row: &Vec<T>| -> Vec<Option<T>> {
        match key_cols {
            Some(cols) => cols.iter().map(|&c| row.get(c).cloned()).collect(),
            None => Vec::new(),
        }
    };
    type Groups<'a, T> = BTreeMap<Vec<Option<T>>, (Vec<&'a Vec<T>>, Vec<&'a Vec<T>>)>;
    let mut groups: Groups<'_, T> = BTreeMap::new();
    for row in original {
        groups.entry(key_of(row)).or_default().0.push(row);
    }
    for row in candidate {
        groups.entry(key_of(row)).or_default().1.push(row);
    }
    for (_, (mut a, mut b)) in groups {
        a.sort();
        b.sort();
        let (mut i, mut j) = (0, 0);
        let mut left_over_a = Vec::new();
        let mut left_over_b = Vec::new();
        while i < a.len() && j < b.len() {
            match a[i].cmp(b[j]) {
                std::cmp::Ordering::Equal => {
                    diff.unchanged_count += 1;
                    i += 1;
                    j += 1;
                }
                std::cmp::Ordering::Less => {
                    left_over_a.push(a[i]);
                    i += 1;
                }
                std::cmp::Ordering::Greater => {
                    left_over_b.push(b[j]);
                    j += 1;
                }
            }
        }
        left_over_a.extend(&a[i..]);
        left_over_b.extend(&b[j..]);
        let paired = if key_cols.is_some() {
            left_over_a.len().min(left_over_b.len())
        } else {
            0
        };
        for k in 0..paired {
            diff.change(left_over_a[k], left_over_b[k], cap);
        }
        for row in &left_over_a[paired..] {
            diff.remove(row, cap);
        }
        for row in &left_over_b[paired..] {
            diff.add(row, cap);
        }
    }
    diff
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRC: &str = "let n = 5;\nT\n| where a > n // keep\n| project a, b\n| take 10";

    fn plan() -> DebugPlan {
        plan_debug(SRC, SRC.len())
    }

    #[test]
    fn fork_replaces_only_the_stage() {
        let p = plan();
        let out = fork_stage(SRC, &p, 1, "  | where a >= n  ").unwrap();
        assert_eq!(
            out,
            "let n = 5;\nT\n| where a >= n // keep\n| project a, b\n| take 10"
        );
        let out = fork_stage(SRC, &p, 0, "U").unwrap();
        assert!(out.starts_with("let n = 5;\nU\n| where"));
        let out = fork_stage(SRC, &p, 2, "project a // only a").unwrap();
        assert_eq!(
            out,
            "let n = 5;\nT\n| where a > n // keep\n| project a // only a\n\n| take 10"
        );
        let out = fork_stage(SRC, &p, 2, "project a, x = toscalar(U | count)").unwrap();
        assert!(out.contains("| project a, x = toscalar(U | count)\n"));
    }

    #[test]
    fn fork_validation() {
        let p = plan();
        assert_eq!(fork_stage(SRC, &p, 1, "  "), Err(ForkError::Empty));
        assert_eq!(fork_stage(SRC, &p, 1, "// c"), Err(ForkError::Empty));
        assert_eq!(
            fork_stage(SRC, &p, 1, "where a | take 1"),
            Err(ForkError::MultipleStages)
        );
        // The blank line would end the query and make the rest another one.
        assert_eq!(
            fork_stage(SRC, &p, 3, "take 10\n\nU"),
            Err(ForkError::MultipleStages)
        );
        assert_eq!(
            fork_stage(SRC, &p, 1, "where a; .drop table T"),
            Err(ForkError::Semicolon)
        );
        assert_eq!(
            fork_stage(SRC, &p, 0, ".drop table T"),
            Err(ForkError::ManagementCommand)
        );
        assert_eq!(
            fork_stage(SRC, &p, 1, "where a == 'open"),
            Err(ForkError::Unlexable)
        );
        assert_eq!(
            fork_stage(SRC, &p, 1, "where (a"),
            Err(ForkError::Unbalanced)
        );
        assert_eq!(
            fork_stage(SRC, &p, 1, "where a)"),
            Err(ForkError::Unbalanced)
        );
        assert_eq!(
            fork_stage(SRC, &p, 9, "where a"),
            Err(ForkError::StageOutOfRange)
        );
        let refused = plan_debug(".show tables", 0);
        assert_eq!(
            fork_stage(".show tables", &refused, 0, "take 1"),
            Err(ForkError::Plan(PlanRefusal::ManagementCommand))
        );
        // A leading pipe on the source stage is not a stage separator.
        assert_eq!(
            fork_stage(SRC, &p, 0, "| U"),
            Err(ForkError::MultipleStages)
        );
    }

    #[test]
    fn paired_requests_share_options() {
        let p = plan();
        let cand = fork_stage(SRC, &p, 1, "where a >= n").unwrap();
        let opts = RequestOptions {
            query_now: Some("2026-12-07T14:02:00Z".into()),
            ..RequestOptions::with_defaults()
        };
        let pairs = compare_requests(
            SRC,
            &p,
            1,
            &cand,
            &[
                RequestMode::Count,
                RequestMode::Preview { rows: 50 },
                RequestMode::Schema,
            ],
            &opts,
        )
        .unwrap();
        assert_eq!(pairs.len(), 3);
        let head = "set query_now = datetime(2026-12-07T14:02:00Z);\nset servertimeout = 30s;\nlet n = 5;\n";
        assert_eq!(
            pairs[0].original,
            format!("{head}T\n| where a > n\n| count")
        );
        assert_eq!(
            pairs[0].candidate,
            format!("{head}T\n| where a >= n\n| count")
        );
        assert!(pairs[1].candidate.ends_with("| take 50"));
        assert!(pairs[2].original.ends_with("| getschema"));
        // The candidate goes through the same refusal rules.
        let cand = fork_stage(SRC, &p, 1, "evaluate python(typeof(*), 'x')").unwrap();
        assert!(matches!(
            compare_requests(SRC, &p, 1, &cand, &[RequestMode::Count], &opts),
            Err(CompareError::Candidate(Refusal::Stage(_)))
        ));
        let cand = fork_stage(SRC, &p, 0, "cluster('x').database('y').T").unwrap();
        assert!(matches!(
            compare_requests(SRC, &p, 1, &cand, &[RequestMode::Count], &opts),
            Err(CompareError::Candidate(Refusal::NeedsApproval(_)))
        ));
        assert_eq!(
            compare_requests(SRC, &p, 1, "T | take 1", &[RequestMode::Count], &opts),
            Err(CompareError::CandidateShape)
        );
    }

    fn rows(v: &[&[i32]]) -> Vec<Vec<i32>> {
        v.iter().map(|r| r.to_vec()).collect()
    }

    #[test]
    fn multiset_without_keys() {
        let a = rows(&[&[1, 1], &[2, 2], &[2, 2], &[3, 3]]);
        let b = rows(&[&[2, 2], &[3, 3], &[4, 4], &[3, 3]]);
        let d = multiset_diff(&a, &b, None, 10);
        assert_eq!(d.unchanged_count, 2);
        assert_eq!(d.removed, rows(&[&[1, 1], &[2, 2]]));
        assert_eq!(d.added, rows(&[&[3, 3], &[4, 4]]));
        assert!(d.changed.is_empty() && !d.truncated);
        // Order of input does not matter.
        let mut b2 = b.clone();
        b2.reverse();
        assert_eq!(multiset_diff(&a, &b2, None, 10), d);
        let empty: Vec<Vec<i32>> = Vec::new();
        let d = multiset_diff(&empty, &empty, None, 10);
        assert_eq!(d, RowDiff::default());
    }

    #[test]
    fn multiset_with_keys() {
        let a = rows(&[&[1, 10], &[2, 20], &[3, 30], &[3, 31]]);
        let b = rows(&[&[1, 10], &[2, 21], &[3, 31], &[5, 50]]);
        let d = multiset_diff(&a, &b, Some(&[0]), 10);
        assert_eq!(d.unchanged_count, 2);
        assert_eq!(d.changed, vec![(vec![2, 20], vec![2, 21])]);
        assert_eq!(d.removed, rows(&[&[3, 30]]));
        assert_eq!(d.added, rows(&[&[5, 50]]));
        // An out-of-range key column groups as a missing value, never panics.
        let d = multiset_diff(&a, &b, Some(&[7]), 10);
        assert_eq!(d.changed_count, 2);
        assert_eq!(d.unchanged_count, 2);
    }

    #[test]
    fn multiset_caps() {
        let a: Vec<Vec<i32>> = (0..50).map(|i| vec![i]).collect();
        let b: Vec<Vec<i32>> = (25..100).map(|i| vec![i]).collect();
        let d = multiset_diff(&a, &b, None, 10);
        assert!(d.truncated);
        assert_eq!(d.removed.len(), 10);
        assert_eq!(d.removed_count, 25);
        assert_eq!(d.added.len(), 10);
        assert_eq!(d.added_count, 50);
        assert_eq!(d.unchanged_count, 25);
        assert_eq!(d.removed[0], vec![0]);
        assert_eq!(d.added[0], vec![50]);
        let d = multiset_diff(&a, &b, None, DEFAULT_DIFF_CAP);
        assert!(!d.truncated);
    }

    #[test]
    fn an_approval_does_not_stretch_to_what_only_the_candidate_reads() {
        let src = "externaldata(a:long) [@'https://x/y.csv']\n| where a > 1";
        let p = plan_debug(src, 0);
        assert_eq!(p.stages[1].approvals, [ApprovalReason::ExternalData]);
        let approved = RequestOptions {
            approved: true,
            ..RequestOptions::with_defaults()
        };
        // Same reason on both sides: the approval covers both.
        let same = fork_stage(src, &p, 1, "where a > 2").unwrap();
        assert!(compare_requests(src, &p, 1, &same, &[RequestMode::Count], &approved).is_ok());
        // The candidate adds a cross-cluster read nobody was asked about.
        let cand = fork_stage(src, &p, 1, "where a in (cluster('other').database('d').T)").unwrap();
        assert_eq!(
            compare_requests(src, &p, 1, &cand, &[RequestMode::Count], &approved),
            Err(CompareError::Candidate(Refusal::NeedsApproval(
                ApprovalReason::CrossCluster
            )))
        );
        // Reason by reason: each missing one is named, then both run.
        let modes = [RequestMode::Count];
        let opts = RequestOptions::with_defaults();
        assert_eq!(
            compare_requests_approved(src, &p, 1, &cand, &modes, &opts, &[]),
            Err(CompareError::Original(Refusal::NeedsApproval(
                ApprovalReason::ExternalData
            )))
        );
        assert_eq!(
            compare_requests_approved(
                src,
                &p,
                1,
                &cand,
                &modes,
                &opts,
                &[ApprovalReason::ExternalData]
            ),
            Err(CompareError::Candidate(Refusal::NeedsApproval(
                ApprovalReason::CrossCluster
            )))
        );
        let pairs = compare_requests_approved(
            src,
            &p,
            1,
            &cand,
            &modes,
            &opts,
            &[ApprovalReason::ExternalData, ApprovalReason::CrossCluster],
        )
        .unwrap();
        assert!(pairs[0].candidate.contains("cluster('other')"));
        // A candidate whose only reason is its own is what the caller saw.
        let plain = "T\n| where a > 1";
        let p = plan_debug(plain, 0);
        let cand = fork_stage(plain, &p, 1, "where a in (cluster('o').database('d').T)").unwrap();
        assert!(compare_requests(plain, &p, 1, &cand, &modes, &approved).is_ok());
    }

    #[test]
    fn a_candidate_cannot_close_a_bracket_it_did_not_open() {
        let p = plan();
        assert_eq!(
            fork_stage(SRC, &p, 1, "where a > 1) | (take 1"),
            Err(ForkError::Unbalanced)
        );
        assert_eq!(
            fork_stage(SRC, &p, 1, "\u{FEFF}.drop table T"),
            Err(ForkError::ManagementCommand)
        );
    }
}
