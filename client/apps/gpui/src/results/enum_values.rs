//! Loads each result slot's enum choices for the grid's Edit Cell ▸ Set
//! Value menu (see [`crate::cell_enum_menu`]).

use gpui::Context;
use sqlly_core::{CellValue, DatabaseType};
use sqlly_services::row_editing::{RowEditOpenOutcome, RowEditOpenRequest, RowEditSession};

use crate::cell_enum_menu::{self, EnumMenuState, SharedEnumMenu};
use crate::row_key_choices::{KeylessTable, SharedKeylessTable};

use super::ResultsView;

/// One slot's Set Value choices for one run.
#[derive(Debug, Clone)]
pub(super) struct EnumSlot {
    run_generation: u64,
    menu: SharedEnumMenu,
    /// The result's table when it has no primary key, from the same
    /// metadata read (see [`crate::row_key_choices::KeylessTable`]).
    keyless: SharedKeylessTable,
    /// A load was started (or ruled out) for this run.
    requested: bool,
}

impl ResultsView {
    /// The slot's shared Set Value state for the current run, created empty
    /// on first use. Grid rebuilds within a run share it.
    pub(super) fn enum_menu_for_slot(&mut self, slot: usize) -> SharedEnumMenu {
        while self.enum_menus.len() <= slot {
            self.enum_menus.push(None);
        }
        if let Some(entry) = &self.enum_menus[slot]
            && entry.run_generation == self.run_generation
        {
            return entry.menu.clone();
        }
        let menu = cell_enum_menu::shared(EnumMenuState::Unavailable);
        self.enum_menus[slot] = Some(EnumSlot {
            run_generation: self.run_generation,
            menu: menu.clone(),
            keyless: SharedKeylessTable::default(),
            requested: false,
        });
        menu
    }

    /// The slot's keyless table for the current run, shared like
    /// [`Self::enum_menu_for_slot`]; empty until the metadata read finds a
    /// table without a primary key.
    pub(super) fn keyless_table_for_slot(&mut self, slot: usize) -> SharedKeylessTable {
        self.enum_menu_for_slot(slot);
        match self.enum_menus.get(slot) {
            Some(Some(entry)) => entry.keyless.clone(),
            _ => SharedKeylessTable::default(),
        }
    }

    /// Start reading the slot's enum columns once per run, when its rows can
    /// be edited. `fk_read_started`: FK-label discovery just started the same
    /// metadata read, and its result fills the choices too.
    pub(super) fn maybe_start_enum_values(
        &mut self,
        slot: usize,
        fk_read_started: bool,
        cx: &mut Context<Self>,
    ) {
        let menu = self.enum_menu_for_slot(slot);
        let Some(Some(entry)) = self.enum_menus.get_mut(slot) else {
            return;
        };
        if entry.requested {
            return;
        }
        entry.requested = true;
        if !self.row_edit_enabled_for_slot(slot) {
            return;
        }
        let (Some(profile), Some(services), Some(sql), Some(rs)) = (
            self.fk_label_profile.clone(),
            self.fk_label_services.clone(),
            self.query_sql.clone(),
            self.result_sets.get(slot),
        ) else {
            return;
        };
        if crate::capabilities::row_editing(profile.database_type)
            .reason()
            .is_some()
        {
            return;
        }
        // No column could carry a value list: skip the catalog read (and,
        // when FK-label discovery shares its read, ignore what it brings).
        if !cell_enum_menu::result_may_have_enum_columns(profile.database_type, &rs.columns) {
            return;
        }
        *menu.borrow_mut() = EnumMenuState::Loading;
        if fk_read_started {
            return;
        }
        // Metadata only: the row seeds nothing here, but the request needs
        // one aligned with the columns.
        let row = rs
            .rows
            .first()
            .cloned()
            .unwrap_or_else(|| vec![CellValue::Null; rs.columns.len()]);
        let request = RowEditOpenRequest {
            sql,
            result_set_index: rs.index,
            columns: rs.columns.clone(),
            row,
            chosen_keys: crate::row_key_choices::chosen_keys_for(&profile),
        };
        let db = profile.database_type;
        let run_generation = self.run_generation;
        let weak = cx.weak_entity();
        let async_cx = cx.to_async();
        cx.spawn(async move |_this, _cx| {
            let outcome = crate::tokio_handle()
                .spawn(async move {
                    services
                        .row_editing
                        .open_insert_session(&profile, request)
                        .await
                })
                .await;
            let mut cx = async_cx.clone();
            let _ = weak.update(&mut cx, |this, _cx| {
                let session = match &outcome {
                    Ok(Ok(RowEditOpenOutcome::Editable(session))) => Some(session.as_ref()),
                    _ => None,
                };
                this.fill_enum_values_from_session(slot, run_generation, db, session);
            });
        })
        .detach();
    }

    /// Settle a loading slot from a metadata read started during
    /// `run_generation` (`None` when the read failed or the result cannot
    /// be edited, which leaves the menu without values).
    pub(super) fn fill_enum_values_from_session(
        &mut self,
        slot: usize,
        run_generation: u64,
        db: DatabaseType,
        session: Option<&RowEditSession>,
    ) {
        let editable = self.row_edit_enabled_for_slot(slot);
        let Some(Some(entry)) = self.enum_menus.get(slot) else {
            return;
        };
        if entry.run_generation != run_generation || run_generation != self.run_generation {
            return;
        }
        *entry.keyless.borrow_mut() = session
            .filter(|_| editable)
            .and_then(KeylessTable::from_session);
        let mut state = entry.menu.borrow_mut();
        if *state != EnumMenuState::Loading {
            return;
        }
        *state = match session {
            Some(session) => {
                EnumMenuState::Loaded(cell_enum_menu::choices_from_session(db, session))
            }
            None => EnumMenuState::Unavailable,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_services::row_editing::{RowEditColumn, TableTarget};

    fn session() -> RowEditSession {
        RowEditSession {
            target: TableTarget {
                schema: "public".into(),
                table: "orders".into(),
            },
            key_columns: vec!["id".into()],
            rowversion_column: None,
            columns: vec![RowEditColumn {
                name: "status".into(),
                data_type: "order_status".into(),
                char_max_length: None,
                precision: None,
                scale: None,
                nullable: true,
                is_primary_key: false,
                is_identity: false,
                is_computed: false,
                is_rowversion: false,
                default_definition: None,
                result_ordinal: Some(0),
                enum_values: vec!["open".into(), "closed".into()],
            }],
            original_row: vec![CellValue::Null],
            foreign_keys: Vec::new(),
            fk_display: Vec::new(),
            check_constraints: Vec::new(),
            incoming_foreign_keys: Vec::new(),
        }
    }

    fn view(
        cx: &mut gpui::TestAppContext,
    ) -> (gpui::Entity<ResultsView>, &mut gpui::VisualTestContext) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        cx.add_window_view(|_window, cx| ResultsView::new(cx))
    }

    #[gpui::test]
    fn a_loading_slot_fills_from_its_own_runs_session_only(cx: &mut gpui::TestAppContext) {
        let (view, cx) = view(cx);
        view.update(cx, |view, _cx| {
            let menu = view.enum_menu_for_slot(0);
            *menu.borrow_mut() = EnumMenuState::Loading;
            let run = view.run_generation;
            // A read from an earlier run never fills this run's menu.
            view.fill_enum_values_from_session(
                0,
                run.wrapping_sub(1),
                DatabaseType::Postgres,
                Some(&session()),
            );
            assert_eq!(*menu.borrow(), EnumMenuState::Loading);
            view.fill_enum_values_from_session(0, run, DatabaseType::Postgres, Some(&session()));
            let EnumMenuState::Loaded(columns) = &*menu.borrow() else {
                panic!("expected loaded choices");
            };
            assert_eq!(columns[&0].values, vec!["open", "closed"]);
            // Rebuilding the grid within the run shares the same state.
            assert!(std::rc::Rc::ptr_eq(&menu, &view.enum_menu_for_slot(0)));
        });
    }

    #[gpui::test]
    fn the_read_records_a_table_without_a_primary_key(cx: &mut gpui::TestAppContext) {
        let (view, cx) = view(cx);
        view.update(cx, |view, _cx| {
            view.query_sql = Some("SELECT * FROM orders".into());
            let keyless = view.keyless_table_for_slot(0);
            let run = view.run_generation;
            // `session()` has key columns: a real primary key is never keyless.
            view.fill_enum_values_from_session(0, run, DatabaseType::Postgres, Some(&session()));
            assert!(keyless.borrow().is_none());
            let mut no_key = session();
            no_key.key_columns.clear();
            view.fill_enum_values_from_session(0, run, DatabaseType::Postgres, Some(&no_key));
            assert_eq!(
                keyless.borrow().as_ref().map(|t| t.target.table.clone()),
                Some("orders".to_string())
            );
            // The grid's menu and later rebuilds in the run share it.
            assert!(std::rc::Rc::ptr_eq(
                &keyless,
                &view.keyless_table_for_slot(0)
            ));
            // A result that cannot be edited never offers it.
            view.query_sql = None;
            view.fill_enum_values_from_session(0, run, DatabaseType::Postgres, Some(&no_key));
            assert!(keyless.borrow().is_none());
        });
    }

    #[gpui::test]
    fn a_failed_read_leaves_the_menu_without_values(cx: &mut gpui::TestAppContext) {
        let (view, cx) = view(cx);
        view.update(cx, |view, _cx| {
            let menu = view.enum_menu_for_slot(0);
            *menu.borrow_mut() = EnumMenuState::Loading;
            let run = view.run_generation;
            view.fill_enum_values_from_session(0, run, DatabaseType::Postgres, None);
            assert_eq!(*menu.borrow(), EnumMenuState::Unavailable);
        });
    }

    #[gpui::test]
    fn a_new_run_starts_a_fresh_menu(cx: &mut gpui::TestAppContext) {
        let (view, cx) = view(cx);
        view.update(cx, |view, _cx| {
            let first = view.enum_menu_for_slot(0);
            *first.borrow_mut() = EnumMenuState::Loading;
            view.run_generation += 1;
            let second = view.enum_menu_for_slot(0);
            assert!(!std::rc::Rc::ptr_eq(&first, &second));
            assert_eq!(*second.borrow(), EnumMenuState::Unavailable);
        });
    }

    #[gpui::test]
    fn a_result_that_cannot_be_edited_never_loads(cx: &mut gpui::TestAppContext) {
        let (view, cx) = view(cx);
        view.update(cx, |view, cx| {
            // No query or connection: the row-edit gate refuses.
            view.maybe_start_enum_values(0, false, cx);
            assert_eq!(
                *view.enum_menu_for_slot(0).borrow(),
                EnumMenuState::Unavailable
            );
        });
    }
}
