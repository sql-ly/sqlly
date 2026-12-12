//! A page drawn as a virtual list: a long page (a header, hundreds of rows,
//! a footer) is cut into entries, and only the entries in view are built
//! and laid out. The page keeps its one scroll area; rows may differ in
//! height (an expanded row is simply a taller entry, or more entries).
//!
//! The view says what the page holds on every render ([`EntryList::sync`]).
//! A new page (another signature) starts at the top; the same page with
//! entries added or removed (a row expanded or collapsed) keeps its scroll
//! position, because only the entries that changed are replaced.

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

use gpui::{ListAlignment, ListState, px};

/// Laid out beyond the visible area, so a short scroll shows built rows.
const OVERDRAW: f32 = 400.0;

/// The entries of one page and the list that draws them. `S` names the
/// page: data, selection and anything else that makes it another page.
pub struct EntryList<E, S> {
    list: ListState,
    shown: RefCell<Option<(S, Rc<Vec<E>>)>>,
}

impl<E: PartialEq, S: PartialEq> EntryList<E, S> {
    pub fn new() -> Self {
        Self {
            list: ListState::new(0, ListAlignment::Top, px(OVERDRAW)),
            shown: RefCell::new(None),
        }
    }

    /// The list to hand to `gpui::list`.
    pub fn state(&self) -> ListState {
        self.list.clone()
    }

    /// Brings the list in step with the page `signature` and its `entries`,
    /// and returns the entries for the row renderer.
    pub fn sync(&self, signature: S, entries: Vec<E>) -> Rc<Vec<E>> {
        let mut shown = self.shown.borrow_mut();
        match shown.as_ref() {
            Some((was, old)) if *was == signature => {
                let Some((range, count)) = changed_span(old, &entries) else {
                    return old.clone();
                };
                self.list.splice(range, count);
            }
            _ => self.list.reset(entries.len()),
        }
        let entries = Rc::new(entries);
        *shown = Some((signature, entries.clone()));
        entries
    }

    /// Scrolls just far enough to show entry `ix`.
    pub fn reveal(&self, ix: usize) {
        self.list.scroll_to_reveal_item(ix);
    }
}

impl<E: PartialEq, S: PartialEq> Default for EntryList<E, S> {
    fn default() -> Self {
        Self::new()
    }
}

/// The smallest replacement that turns `old` into `new`: the range of
/// `old` to drop and how many entries of `new` take its place. `None` when
/// they are the same.
pub fn changed_span<E: PartialEq>(old: &[E], new: &[E]) -> Option<(Range<usize>, usize)> {
    let prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    if prefix == old.len() && prefix == new.len() {
        return None;
    }
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    Some((prefix..old.len() - suffix, new.len() - prefix - suffix))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `old` after the replacement [`changed_span`] names.
    fn applied(old: &[u32], new: &[u32]) -> Vec<u32> {
        let Some((range, count)) = changed_span(old, new) else {
            return old.to_vec();
        };
        let mut out = old.to_vec();
        out.splice(
            range.clone(),
            new[range.start..range.start + count].iter().copied(),
        );
        out
    }

    #[test]
    fn the_same_entries_change_nothing() {
        assert_eq!(changed_span(&[1, 2, 3], &[1, 2, 3]), None);
        assert_eq!(changed_span::<u32>(&[], &[]), None);
    }

    #[test]
    fn an_expanded_row_adds_only_its_own_entries() {
        // Row 2 opens: two entries appear right under it.
        assert_eq!(
            changed_span(&[1, 2, 3, 4], &[1, 2, 20, 21, 3, 4]),
            Some((2..2, 2))
        );
        // And closes again.
        assert_eq!(
            changed_span(&[1, 2, 20, 21, 3, 4], &[1, 2, 3, 4]),
            Some((2..4, 0))
        );
    }

    #[test]
    fn the_replacement_always_gives_the_new_entries() {
        let cases: &[(&[u32], &[u32])] = &[
            (&[], &[1, 2]),
            (&[1, 2], &[]),
            (&[1, 2, 3], &[1, 9, 3]),
            (&[1, 2, 3], &[4, 5, 6, 7]),
            (&[1, 1, 1], &[1, 1]),
            (&[1, 2, 1, 2], &[1, 2, 1, 2, 1, 2]),
            (&[5, 1, 2], &[1, 2]),
            (&[1, 2], &[1, 2, 3]),
        ];
        for (old, new) in cases {
            assert_eq!(applied(old, new), new.to_vec(), "{old:?} -> {new:?}");
        }
    }

    #[test]
    fn repeated_entries_never_make_the_spans_overlap() {
        // The prefix takes both 1s; the suffix must not count them again.
        let (range, count) = changed_span(&[1, 1], &[1, 1, 1]).expect("changed");
        assert!(range.start <= range.end);
        assert_eq!((range, count), (2..2, 1));
    }
}
