//! Named saved searches in the playground: save, rename, delete, list, and
//! rerun at the pinned or the current version. Files live in
//! `<data dir>/SQLLY/saved-searches` (see `SavedSearchStore`); every store
//! call runs off the UI thread.

use gpui::{AppContext as _, Context, Entity, Subscription, Window};
use gpui_component::IndexPath;
use gpui_component::input::{InputEvent, InputState};
use gpui_component::select::{SelectEvent, SelectState};
use sqlly_services::retrieval_lab::saved_search::{
    SavedSearch, SavedSearchError, SavedSearchStore,
};

use super::model::{RerunVersion, load_saved, saved_config, saved_inputs};
use super::{SearchPlaygroundPanel, selected_row};
use crate::lance::op_host;
use crate::lance::view_model::{LanceErrorKind, OperationState};

/// Typed saved-search failure kept in state and formatted in the active
/// language at render time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SavedFailure {
    InvalidName,
    DuplicateName(String),
    Other(String),
}

impl From<&SavedSearchError> for SavedFailure {
    fn from(error: &SavedSearchError) -> Self {
        match error {
            SavedSearchError::InvalidName => Self::InvalidName,
            SavedSearchError::DuplicateName(name) => Self::DuplicateName(name.clone()),
            other => Self::Other(other.to_string()),
        }
    }
}

/// What the last saved-search action did, for the status line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SavedStatus {
    Saved(String),
    Renamed(String),
    Deleted(String),
    Opened { name: String, version: Option<u64> },
    Failed(SavedFailure),
}

pub(super) struct SavedSearches {
    pub(super) store: SavedSearchStore,
    pub(super) list: Vec<SavedSearch>,
    pub(super) unreadable: usize,
    pub(super) selected: Option<usize>,
    pub(super) dont_store_inputs: bool,
    pub(super) confirm_delete: bool,
    pub(super) status: Option<SavedStatus>,
    pub(super) loading: bool,
    pub(super) operation: OperationState,
    pub(super) name_input: Entity<InputState>,
    pub(super) select: Entity<SelectState<Vec<String>>>,
    select_dirty: bool,
    closed: bool,
}

impl SavedSearches {
    pub(super) fn new(window: &mut Window, cx: &mut Context<SearchPlaygroundPanel>) -> Self {
        Self {
            store: SavedSearchStore::open_default(),
            list: Vec::new(),
            unreadable: 0,
            selected: None,
            dont_store_inputs: false,
            confirm_delete: false,
            status: None,
            loading: false,
            operation: OperationState::default(),
            name_input: cx.new(|cx| {
                InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                    window,
                    cx,
                    "lance.search.playground.saved_name_placeholder",
                ))
            }),
            select: cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx)),
            select_dirty: false,
            closed: false,
        }
    }

    pub(super) fn subscriptions(
        &self,
        window: &mut Window,
        cx: &mut Context<SearchPlaygroundPanel>,
    ) -> Vec<Subscription> {
        vec![
            cx.subscribe_in(
                &self.select,
                window,
                |this, select, event: &SelectEvent<Vec<String>>, _, cx| {
                    if let Some(row) = selected_row(select, event, cx) {
                        this.saved.selected = Some(row);
                        this.saved.confirm_delete = false;
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(
                &self.name_input,
                window,
                |this, _, event: &InputEvent, _, cx| {
                    if let InputEvent::PressEnter { .. } = event {
                        this.save_search(cx);
                    }
                },
            ),
        ]
    }

    pub(super) fn selected(&self) -> Option<&SavedSearch> {
        self.selected.and_then(|row| self.list.get(row))
    }

    pub(super) fn mark_select_dirty(&mut self) {
        self.select_dirty = true;
    }

    pub(super) fn shutdown(&mut self) {
        self.closed = true;
        self.operation.close();
    }
}

pub(super) fn failure_text(failure: &SavedFailure) -> String {
    match failure {
        SavedFailure::InvalidName => crate::localization::format(
            "lance.search.playground.saved_invalid_name",
            &[(
                "max",
                &sqlly_services::retrieval_lab::saved_search::MAX_SAVED_SEARCH_NAME_CHARS
                    .to_string(),
            )],
        ),
        SavedFailure::DuplicateName(name) => crate::localization::format(
            "lance.search.playground.saved_duplicate_name",
            &[("name", name)],
        ),
        SavedFailure::Other(detail) => detail.clone(),
    }
}

impl SearchPlaygroundPanel {
    /// Re-reads this table's saved searches.
    pub(super) fn reload_saved(&mut self, cx: &mut Context<Self>) {
        let Some(context) = &self.context else {
            return;
        };
        if self.saved.closed {
            return;
        }
        let store = self.saved.store.clone();
        let (connection, table) = (context.connection_id.clone(), context.table.clone());
        self.saved.loading = true;
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.saved.operation,
            move |cancellation| async move {
                if cancellation.is_cancelled() {
                    return Ok(None);
                }
                store.list().map(|(all, failures)| {
                    if cancellation.is_cancelled() {
                        return None;
                    }
                    let mine: Vec<SavedSearch> = all
                        .into_iter()
                        .filter(|search| {
                            search.connection_id == connection && search.table == table
                        })
                        .collect();
                    Some((mine, failures.len()))
                })
            },
            |this, generation, result, cx| {
                if this.saved.closed {
                    return;
                }
                match result {
                    Ok(None) => {
                        if this
                            .saved
                            .operation
                            .fail(generation, LanceErrorKind::Cancelled)
                        {
                            this.saved.loading = false;
                        }
                    }
                    Ok(Some((list, unreadable))) => {
                        if !this.saved.operation.succeed(generation) {
                            return;
                        }
                        this.saved.loading = false;
                        this.set_saved_list(list, unreadable);
                    }
                    Err(error) => {
                        if !this
                            .saved
                            .operation
                            .fail(generation, LanceErrorKind::Failed)
                        {
                            return;
                        }
                        this.saved.loading = false;
                        this.saved.status = Some(SavedStatus::Failed(SavedFailure::from(&error)));
                    }
                }
                cx.notify();
            },
        );
    }

    fn set_saved_list(&mut self, list: Vec<SavedSearch>, unreadable: usize) {
        let previous = self.saved.selected().map(|search| search.id.clone());
        self.saved.list = list;
        self.saved.unreadable = unreadable;
        self.saved.selected = previous
            .and_then(|id| self.saved.list.iter().position(|search| search.id == id))
            .or_else(|| (!self.saved.list.is_empty()).then_some(0));
        self.saved.confirm_delete = false;
        self.saved.select_dirty = true;
    }

    /// Rebuilds the saved-search select after the list changed.
    pub(super) fn sync_saved_select(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.saved.select_dirty {
            return;
        }
        self.saved.select_dirty = false;
        let items: Vec<String> = self
            .saved
            .list
            .iter()
            .map(|search| match search.pinned_version {
                Some(version) => crate::localization::format(
                    "lance.search.playground.saved_item_pinned",
                    &[("name", &search.name), ("version", &version.to_string())],
                ),
                None => search.name.clone(),
            })
            .collect();
        let selected = self.saved.selected.map(IndexPath::new);
        self.saved.select.update(cx, |select, cx| {
            select.set_items(items, window, cx);
            select.set_selected_index(selected, window, cx);
        });
    }

    pub(super) fn toggle_dont_store_inputs(&mut self, value: bool, cx: &mut Context<Self>) {
        self.saved.dont_store_inputs = value;
        cx.notify();
    }

    /// Saves the current search under the typed name, pinned to the version
    /// the tab last resolved.
    pub(super) fn save_search(&mut self, cx: &mut Context<Self>) {
        if self.saved.closed {
            return;
        }
        if let Err(error) = self.draft.check_saveable() {
            self.show_validation(error, cx);
            return;
        }
        let Some(context) = &self.context else {
            return;
        };
        let name = self.saved.name_input.read(cx).value().to_string();
        let mut vector = context.vector.clone();
        vector.metric = self.metric;
        let search = SavedSearch::new(
            &name,
            context.connection_id.clone(),
            context.table.clone(),
            self.pinned_version
                .or(context.tab_version)
                .or(context.resolved_version),
            saved_config(&self.draft, &vector),
            saved_inputs(&self.draft, &vector),
            !self.saved.dont_store_inputs,
        );
        let search = match search {
            Ok(search) => search,
            Err(error) => {
                self.saved.status = Some(SavedStatus::Failed(SavedFailure::from(&error)));
                cx.notify();
                return;
            }
        };
        self.saved.loading = false;
        let store = self.saved.store.clone();
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.saved.operation,
            move |cancellation| async move {
                if cancellation.is_cancelled() {
                    return Ok(None);
                }
                store.save(&search).map(|_| Some(search))
            },
            |this, generation, result, cx| {
                if this.saved.closed {
                    return;
                }
                match result {
                    Ok(None) => {
                        this.saved
                            .operation
                            .fail(generation, LanceErrorKind::Cancelled);
                    }
                    Ok(Some(search)) => {
                        if !this.saved.operation.succeed(generation) {
                            return;
                        }
                        this.saved.status = Some(SavedStatus::Saved(search.name.clone()));
                        let id = search.id.clone();
                        this.saved.list.push(search);
                        this.saved.list.sort_by(|a, b| {
                            a.name
                                .to_lowercase()
                                .cmp(&b.name.to_lowercase())
                                .then_with(|| a.id.cmp(&b.id))
                        });
                        this.saved.selected =
                            this.saved.list.iter().position(|search| search.id == id);
                        this.saved.confirm_delete = false;
                        this.saved.select_dirty = true;
                    }
                    Err(error) => {
                        if !this
                            .saved
                            .operation
                            .fail(generation, LanceErrorKind::Failed)
                        {
                            return;
                        }
                        this.saved.status = Some(SavedStatus::Failed(SavedFailure::from(&error)));
                    }
                }
                cx.notify();
            },
        );
    }

    pub(super) fn rename_selected(&mut self, cx: &mut Context<Self>) {
        if self.saved.closed {
            return;
        }
        let Some(id) = self.saved.selected().map(|search| search.id.clone()) else {
            return;
        };
        let name = self.saved.name_input.read(cx).value().to_string();
        self.saved.loading = false;
        let store = self.saved.store.clone();
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.saved.operation,
            move |cancellation| async move {
                if cancellation.is_cancelled() {
                    return Ok(None);
                }
                store.rename(&id, &name).map(Some)
            },
            |this, generation, result, cx| {
                if this.saved.closed {
                    return;
                }
                match result {
                    Ok(None) => {
                        this.saved
                            .operation
                            .fail(generation, LanceErrorKind::Cancelled);
                    }
                    Ok(Some(renamed)) => {
                        if !this.saved.operation.succeed(generation) {
                            return;
                        }
                        this.saved.status = Some(SavedStatus::Renamed(renamed.name.clone()));
                        this.reload_saved(cx);
                    }
                    Err(error) => {
                        if !this
                            .saved
                            .operation
                            .fail(generation, LanceErrorKind::Failed)
                        {
                            return;
                        }
                        this.saved.status = Some(SavedStatus::Failed(SavedFailure::from(&error)));
                    }
                }
                cx.notify();
            },
        );
    }

    /// The first press asks for confirmation; the second deletes.
    pub(super) fn delete_selected(&mut self, cx: &mut Context<Self>) {
        if self.saved.closed {
            return;
        }
        let Some(search) = self.saved.selected().cloned() else {
            return;
        };
        if !self.saved.confirm_delete {
            self.saved.confirm_delete = true;
            cx.notify();
            return;
        }
        self.saved.confirm_delete = false;
        self.saved.loading = false;
        let store = self.saved.store.clone();
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.saved.operation,
            move |cancellation| async move {
                if cancellation.is_cancelled() {
                    return Ok(None);
                }
                store.delete(&search.id).map(|()| Some(search.name))
            },
            |this, generation, result, cx| {
                if this.saved.closed {
                    return;
                }
                match result {
                    Ok(None) => {
                        this.saved
                            .operation
                            .fail(generation, LanceErrorKind::Cancelled);
                    }
                    Ok(Some(name)) => {
                        if !this.saved.operation.succeed(generation) {
                            return;
                        }
                        this.saved.status = Some(SavedStatus::Deleted(name));
                        this.reload_saved(cx);
                    }
                    Err(error) => {
                        if !this
                            .saved
                            .operation
                            .fail(generation, LanceErrorKind::Failed)
                        {
                            return;
                        }
                        this.saved.status = Some(SavedStatus::Failed(SavedFailure::from(&error)));
                    }
                }
                cx.notify();
            },
        );
    }

    /// Loads the selected search into the forms; the table view then reruns
    /// it at the chosen version.
    pub(super) fn open_selected(
        &mut self,
        rerun: RerunVersion,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(search) = self.saved.selected().cloned() else {
            return;
        };
        let loaded = load_saved(&search, rerun);
        self.saved.status = Some(SavedStatus::Opened {
            name: search.name.clone(),
            version: loaded.version,
        });
        self.apply_loaded(&loaded, window, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_failure_preserves_structured_variants_and_formats_at_render_time() {
        let invalid = SavedFailure::from(&SavedSearchError::InvalidName);
        assert_eq!(invalid, SavedFailure::InvalidName);
        assert!(!failure_text(&invalid).is_empty());

        let dup = SavedFailure::from(&SavedSearchError::DuplicateName("alpha".into()));
        assert_eq!(dup, SavedFailure::DuplicateName("alpha".into()));
        assert!(failure_text(&dup).contains("alpha"));

        let other = SavedFailure::from(&SavedSearchError::NotFound("id-1".into()));
        assert!(matches!(other, SavedFailure::Other(_)));
        assert!(failure_text(&other).contains("id-1"));
    }
}
