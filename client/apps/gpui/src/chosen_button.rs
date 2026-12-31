//! How a button shows that it is the chosen one of a few.

use gpui_component::Selectable as _;
use gpui_component::button::{Button, ButtonVariants as _};

pub(crate) trait ChosenButton {
    /// Filled when `on`, outlined when not. An outlined button that is only
    /// `selected` is filled with the border colour, on which its label is hard
    /// to read (about 3:1).
    fn chosen(self, on: bool) -> Self;
}

impl ChosenButton for Button {
    fn chosen(self, on: bool) -> Self {
        if on {
            self.primary().selected(true)
        } else {
            self.outline()
        }
    }
}
