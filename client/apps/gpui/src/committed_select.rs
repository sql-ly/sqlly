//! A searchable-select item whose trigger shows the *committed* choice.
//!
//! gpui-component 0.11's `Select` draws its trigger from the list cursor, so
//! while the menu is open the trigger already reads the highlighted row: the
//! connection editor showed "Azure Data Explorer (Kusto)" above a SQL Server
//! form until Enter. The trigger asks the highlighted item for its
//! `display_title`; every [`CommittedItem`] answers with the shared committed
//! label instead, so the trigger changes only on confirm.

use std::cell::RefCell;
use std::rc::Rc;

use gpui::{AnyElement, IntoElement, SharedString};
use gpui_component::select::SelectItem as SearchableListItem;

/// The committed label, shared by every item of one select.
#[derive(Clone, Default)]
pub struct Committed(Rc<RefCell<Option<SharedString>>>);

impl Committed {
    pub fn set(&self, label: impl Into<SharedString>) {
        *self.0.borrow_mut() = Some(label.into());
    }

    pub fn get(&self) -> Option<SharedString> {
        self.0.borrow().clone()
    }
}

#[derive(Clone)]
pub struct CommittedItem {
    label: String,
    committed: Committed,
}

impl CommittedItem {
    pub fn list(labels: Vec<String>, committed: &Committed) -> Vec<Self> {
        labels
            .into_iter()
            .map(|label| Self {
                label,
                committed: committed.clone(),
            })
            .collect()
    }
}

impl SearchableListItem for CommittedItem {
    type Value = String;

    fn title(&self) -> SharedString {
        SharedString::from(self.label.clone())
    }

    fn value(&self) -> &Self::Value {
        &self.label
    }

    fn display_title(&self) -> Option<AnyElement> {
        self.committed.get().map(IntoElement::into_any_element)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_item_shows_the_committed_label_not_its_own() {
        let committed = Committed::default();
        let items = CommittedItem::list(vec!["SQL Server".into(), "Kusto".into()], &committed);
        assert!(items[1].display_title().is_none(), "nothing committed yet");
        committed.set("SQL Server");
        assert_eq!(committed.get().as_deref(), Some("SQL Server"));
        assert!(items[1].display_title().is_some());
        assert_eq!(
            items[1].title().as_ref(),
            "Kusto",
            "the row itself still reads Kusto"
        );
    }
}
