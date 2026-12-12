//! One way to keep a built grid: every Fabric Studio grid (access, table
//! health, schedules) is held with the signature it was built from and is
//! built again only when that signature changes. A grid kept this way keeps
//! its scroll position, sort and column widths between frames.
//!
//! The signature is whatever decides the grid's content: revision counters
//! where the inputs have them, or the rows themselves where they depend on
//! the clock.

use std::cell::RefCell;

/// A built grid `G` and the signature `S` it was built from.
pub struct GridCache<S, G> {
    held: RefCell<Option<(S, G)>>,
}

impl<S, G> Default for GridCache<S, G> {
    fn default() -> Self {
        Self {
            held: RefCell::new(None),
        }
    }
}

impl<S: PartialEq, G: Clone> GridCache<S, G> {
    /// The grid for `signature`: the held one when it was built from the
    /// same signature, else a new one from `build`. A build that fails
    /// (`None`) drops the held grid, so nothing stale stays on show.
    pub fn get_or_build(&self, signature: S, build: impl FnOnce() -> Option<G>) -> Option<G> {
        if let Some((held, grid)) = self.held.borrow().as_ref()
            && *held == signature
        {
            return Some(grid.clone());
        }
        // Not borrowed while building: `build` may read the view.
        let grid = build();
        *self.held.borrow_mut() = grid.clone().map(|grid| (signature, grid));
        grid
    }

    /// The held grid, whatever it was built from.
    pub fn grid(&self) -> Option<G> {
        self.held.borrow().as_ref().map(|(_, grid)| grid.clone())
    }

    /// Something read from the held grid's signature.
    pub fn with_signature<R>(&self, read: impl FnOnce(&S) -> R) -> Option<R> {
        self.held.borrow().as_ref().map(|(sig, _)| read(sig))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn a_grid_is_built_once_per_signature() {
        let cache: GridCache<(u64, &str), u32> = GridCache::default();
        let builds = Cell::new(0);
        let build = || {
            builds.set(builds.get() + 1);
            Some(builds.get())
        };
        assert_eq!(cache.get_or_build((1, "en"), build), Some(1));
        assert_eq!(cache.get_or_build((1, "en"), build), Some(1), "kept");
        assert_eq!(builds.get(), 1);
        assert_eq!(cache.get_or_build((2, "en"), build), Some(2), "new data");
        assert_eq!(
            cache.get_or_build((2, "de"), build),
            Some(3),
            "new language"
        );
        assert_eq!(cache.grid(), Some(3));
        assert_eq!(cache.with_signature(|sig| sig.1), Some("de"));
    }

    #[test]
    fn a_failed_build_leaves_nothing_stale_and_is_tried_again() {
        let cache: GridCache<u64, u32> = GridCache::default();
        assert_eq!(cache.get_or_build(1, || Some(10)), Some(10));
        assert_eq!(cache.get_or_build(2, || None), None);
        assert_eq!(cache.grid(), None, "the grid of signature 1 is gone");
        assert_eq!(cache.get_or_build(2, || Some(20)), Some(20));
    }
}
