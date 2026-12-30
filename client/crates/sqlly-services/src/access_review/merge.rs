//! Two copies of one review that were decided on apart: in two windows, or in two SQLly programs.

use super::decisions::{append_decision, current_decisions};
use super::gaps::{Acceptance, append_acceptance};
use super::model::{AccessReview, DecisionRecord, LibraryCopy};

/// What became of a copy next to the one that was already there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kept {
    /// It has everything the other one had.
    Alone,
    /// The other one had more, which is now in it.
    Merged,
    /// Both decided differently on the same access, so this one is a second copy.
    Both,
    /// The one that was there could not be read, so this one is a second copy.
    Unread,
}

/// A review as it was kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Saved {
    pub review: AccessReview,
    pub kept: Kept,
}

impl Saved {
    pub fn alone(review: AccessReview) -> Self {
        Self {
            review,
            kept: Kept::Alone,
        }
    }

    pub(super) fn beside(mut review: AccessReview, kept: Kept) -> Self {
        let last = review.decisions.last();
        let label = last.map_or_else(
            || review.finished_at_utc.clone(),
            |d| format!("{}, {}", d.reviewer, d.decided_at_utc),
        );
        review.library_copy = Some(LibraryCopy::of_file(&label));
        Self { review, kept }
    }
}

/// Puts `mine` in the place of `there` without losing a decision of either.
pub fn combine(there: &AccessReview, mine: AccessReview) -> Saved {
    match merge(there, &mine) {
        Some(review) => {
            let kept = if mine.holds(&review) {
                Kept::Alone
            } else {
                Kept::Merged
            };
            Saved { review, kept }
        }
        None => Saved::beside(mine, Kept::Both),
    }
}

/// `mine` in the place of `there`, with the decisions and acceptances of both. `None` when they
/// decide differently on the same access, or are not the same review.
pub fn merge(there: &AccessReview, mine: &AccessReview) -> Option<AccessReview> {
    if there.content_sha256 != mine.content_sha256 {
        return None;
    }
    let (theirs, ours) = apart(&there.decisions, &mine.decisions, same_decision);
    let mut merged = mine.clone();
    merged.library_copy.clone_from(&there.library_copy);
    merged.baseline = merged.baseline.or_else(|| there.baseline.clone());
    merged.decisions.clone_from(&there.decisions);
    merged.acceptances.clone_from(&there.acceptances);
    // By time, so that the newer of two equal decisions is the current one. What comes before the
    // last record both have stays as it is.
    let shared = (there.decisions.iter())
        .rposition(|r| !theirs.iter().any(|t| std::ptr::eq(*t, r)))
        .map_or(0, |n| n + 1);
    let mut newer = merged.decisions.split_off(shared).into_iter().peekable();
    for record in &ours {
        while let Some(r) = newer.next_if(|r| r.decided_at_utc <= record.decided_at_utc) {
            append_decision(&mut merged, r);
        }
        append_decision(&mut merged, (*record).clone());
    }
    for r in newer {
        append_decision(&mut merged, r);
    }
    if !stands(&theirs, there, &merged) || !stands(&ours, mine, &merged) {
        return None;
    }
    let (_, ours) = apart(&there.acceptances, &mine.acceptances, same_acceptance);
    for record in ours {
        append_acceptance(&mut merged, record.clone());
    }
    Some(merged)
}

/// Whether the first copy has every decision and acceptance of the second, in whatever order.
pub(super) fn has_all(first: &AccessReview, second: &AccessReview) -> bool {
    apart(&second.decisions, &first.decisions, same_decision)
        .0
        .is_empty()
        && apart(&second.acceptances, &first.acceptances, same_acceptance)
            .0
            .is_empty()
}

fn same_decision(a: &DecisionRecord, b: &DecisionRecord) -> bool {
    a.items == b.items
        && a.decision == b.decision
        && a.reviewer == b.reviewer
        && a.note == b.note
        && a.decided_at_utc == b.decided_at_utc
}

fn same_acceptance(a: &Acceptance, b: &Acceptance) -> bool {
    a.kinds == b.kinds
        && a.groups == b.groups
        && a.servers == b.servers
        && a.accepted_by == b.accepted_by
        && a.reason == b.reason
        && a.accepted_at_utc == b.accepted_at_utc
}

/// Whether what one side decided apart from the other is what counts after the merge.
fn stands(records: &[&DecisionRecord], side: &AccessReview, merged: &AccessReview) -> bool {
    let (before, now) = (current_decisions(side), current_decisions(merged));
    let same = |item: &String| match (before.get(item), now.get(item)) {
        (Some(before), Some(now)) => before.decision == now.decision,
        _ => false,
    };
    records.iter().flat_map(|r| &r.items).all(same)
}

/// The records only the first log has, and those only the second one has.
fn apart<'a, T>(
    first: &'a [T],
    second: &'a [T],
    same: impl Fn(&T, &T) -> bool,
) -> (Vec<&'a T>, Vec<&'a T>) {
    let mut only_first: Vec<&T> = first.iter().collect();
    let mut only_second = Vec::new();
    for record in second {
        match only_first.iter().position(|r| same(r, record)) {
            Some(n) => {
                only_first.remove(n);
            }
            None => only_second.push(record),
        }
    }
    (only_first, only_second)
}
