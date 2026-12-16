//! Old home of the fill-the-pane grid helper, which now lives in
//! [`super::view_support`]; kept so existing `grid_fill::filling_grid`
//! imports keep compiling.

// Callers have moved to `view_support::filling_grid`; the alias stays for
// any that have not.
#[allow(unused_imports)]
pub(super) use super::view_support::filling_grid;
