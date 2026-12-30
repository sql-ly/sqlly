//! The one way into the staged edits. They are saved together, in one table of
//! one place, so each must be of rows that are shown now and come from there.

use sqlly_core::ConnectionProfile;
use sqlly_lang::sqlmodel::DatabaseType;
use sqlly_services::row_editing::RowEditSession;

use super::ResultsView;
use crate::localization::{format, text};

/// Leave to stage edits in `session`, which only [`ResultsView::may_stage`]
/// gives.
#[derive(Clone)]
pub(crate) struct Staging {
    pub(crate) session: RowEditSession,
    pub(crate) run: u64,
    _checked: (),
}

impl std::ops::Deref for Staging {
    type Target = RowEditSession;

    fn deref(&self) -> &RowEditSession {
        &self.session
    }
}

/// The tests of the batch itself need no rows.
#[cfg(test)]
impl From<RowEditSession> for Staging {
    fn from(session: RowEditSession) -> Self {
        Self {
            session,
            run: 0,
            _checked: (),
        }
    }
}

#[cfg(test)]
impl ResultsView {
    /// Replace All in the find bar of the grid.
    pub(crate) fn replaces_all(&mut self, find: &str, with: &str, cx: &mut gpui::Context<Self>) {
        self.grid_find.query = find.into();
        self.grid_find.replace = with.into();
        self.apply_grid_find(cx);
        self.grid_find_replace(true, cx);
    }

    pub(crate) fn said(&self) -> &[String] {
        &self.messages
    }
}

impl ResultsView {
    /// Whether edits in `session`, opened for the rows of `run`, can be staged
    /// now. If not, the person reads why.
    pub(super) fn may_stage(
        &mut self,
        session: RowEditSession,
        run: u64,
        cx: &mut gpui::Context<Self>,
    ) -> Option<Staging> {
        if let Some(reason) = self.why_not_staged(Some(run), Some(&session)) {
            self.messages.push(reason);
            self.show_messages = true;
            cx.notify();
            return None;
        }
        let place = self.rows_came_from().cloned();
        self.pending.begin_in(place.as_ref());
        Some(Staging {
            session,
            run,
            _checked: (),
        })
    }

    /// Why an edit can't be staged: its rows are gone, nobody knows where they
    /// are from, or it can't join the edits staged already.
    pub(crate) fn why_not_staged(
        &self,
        run: Option<u64>,
        session: Option<&RowEditSession>,
    ) -> Option<String> {
        if run.is_some_and(|run| run != self.run_generation) {
            return Some(text("shell.cells.results_changed_before_staging"));
        }
        if self.fk_label_profile.is_some() && self.rows_came_from().is_none() {
            return Some(text("shell.execute.rows_of_earlier_run"));
        }
        if self.rows_read_before_use() {
            return Some(text("shell.execute.rows_read_before_use"));
        }
        self.why_not_together(session)
    }

    /// Why the rows shown now, or those of `session`, have nothing to do with
    /// what is staged. Those edits can still be saved where they belong.
    pub(crate) fn why_not_together(&self, session: Option<&RowEditSession>) -> Option<String> {
        let staged = self.pending.current();
        if staged.is_empty() {
            return None;
        }
        let elsewhere =
            crate::app::why_not_staged_together(staged.place.as_deref(), self.rows_came_from());
        if elsewhere.is_some() {
            return elsewhere;
        }
        let table = &staged.session.as_ref()?.target;
        (*table != session?.target).then(|| {
            let table = table.quoted_for(self.staged_db_type());
            format("shell.staged_save.other_table", &[("table", &table)])
        })
    }

    /// [`Self::request_cell_action`] after the person was asked something. The
    /// rows of `run` are gone after another one, and `row` is another then.
    pub(crate) fn request_cell_action_of(
        &mut self,
        run: u64,
        slot: usize,
        (row, column): (usize, usize),
        action: crate::cell_actions::CellAction,
        cx: &mut gpui::Context<Self>,
    ) {
        if run != self.run_generation {
            self.messages
                .push(text("shell.cells.results_changed_before_staging"));
            self.show_messages = true;
            cx.notify();
            return;
        }
        self.request_cell_action(slot, row, column, action, cx);
    }

    /// The session of the staged edits, if it was opened for the rows shown
    /// now. After another run it can be of another table, or find the key in
    /// another column.
    pub(super) fn session_of_this_run(&self) -> Option<(RowEditSession, u64)> {
        let staged = self.pending.current();
        let session = staged.session.clone()?;
        (staged.run == self.run_generation).then_some((session, staged.run))
    }

    /// Where the staged edits are saved, if anything is staged.
    pub(crate) fn staged_place(&self) -> Option<&ConnectionProfile> {
        self.pending.current().place.as_deref()
    }

    /// The engine of the staged edits: the rows may be another's by now.
    pub(super) fn staged_db_type(&self) -> DatabaseType {
        match self.staged_place() {
            Some(place) if self.why_not_together(None).is_some() => place.database_type,
            _ => self.source_db_type(),
        }
    }
}
