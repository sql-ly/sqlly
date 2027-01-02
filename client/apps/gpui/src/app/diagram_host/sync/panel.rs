//! The "Compare with database" panel beside the canvas.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use gpui::{Context, Window};
use sqlly_diagram_introspection::ImportResult;
use sqlly_diagram_introspection::design_diff::{
    CompareError, Comparison, Decision, SchemaChange, Side, What, compare, live_diagram,
    mark_applied, resolve,
};
use sqlly_diagram_model::{Diagram, DiagramId, RelationshipKind};
use sqlly_diagram_ui_gpui::canvas::{CanvasMarks, EntityMark, MarkKind};

use super::super::{
    DiagramHostEvent, DiagramStudioHost, LiveSourceBinding, place_new_entities_preserving_layout,
};
use super::{Baseline, MigrationRequest, forget_database, load_baseline, save_baseline};
use crate::app::StatusLevel;
use crate::localization::{format, text};

mod view;
mod words;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Section {
    Both,
    Database,
    Diagram,
    LosesData,
    ByHand,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Row {
    Section(Section, usize),
    Change(usize),
    ByHand(usize),
}

/// One comparison and what the user picked in it.
pub(in crate::app::diagram_host) struct ComparePanel {
    binding: LiveSourceBinding,
    live: Diagram,
    comparison: Comparison,
    /// The session generation the comparison was made for.
    generation: u64,
    /// Database changes to take into the diagram.
    take: BTreeSet<usize>,
    /// Decisions on changes made on both sides.
    settled: BTreeMap<usize, Decision>,
    include_destructive: bool,
    /// A script is being prepared.
    writing: bool,
    rows: Arc<Vec<Row>>,
}

/// Whether a database change starts out ticked. A whole table does not: the
/// diagram may show a part of the database on purpose, and a table that is
/// gone takes a card with it. Nor does a column that is gone: PostgreSQL also
/// hides the columns a login may not use. Without a base "only in the database" may just
/// as well be something the user took out of the diagram.
fn ticked_at_first(change: &SchemaChange, had_base: bool) -> bool {
    had_base
        && change.side == Side::Database
        && !matches!(
            change.what,
            What::Table { .. }
                | What::Column {
                    in_design: true,
                    ..
                }
        )
}

/// Whether two comparisons mean the same difference. Labels are left out: they
/// change when the design renames the table.
fn same_change(a: &SchemaChange, b: &SchemaChange) -> bool {
    let same_what = match (&a.what, &b.what) {
        (
            What::ForeignKey {
                in_design: a,
                relationship: x,
                ..
            },
            What::ForeignKey {
                in_design: b,
                relationship: y,
                ..
            },
        ) => a == b && x == y,
        (
            What::Column {
                in_design: a,
                column: x,
                ..
            },
            What::Column {
                in_design: b,
                column: y,
                ..
            },
        ) => a == b && x == y,
        (a, b) => a == b,
    };
    same_what && a.side == b.side && a.table == b.table && a.live_table == b.live_table
}

/// The rows of the list, with the changes that need an answer first and the
/// steps that lose data in a section of their own.
fn rows_of(comparison: &Comparison) -> Vec<Row> {
    let section = |change: &SchemaChange| match change.side {
        Side::Conflict => Section::Both,
        Side::Database => Section::Database,
        Side::Design if change.drops_data() => Section::LosesData,
        Side::Design => Section::Diagram,
    };
    let mut rows = Vec::with_capacity(comparison.changes.len() + 5);
    for wanted in [
        Section::Both,
        Section::Database,
        Section::Diagram,
        Section::LosesData,
    ] {
        let found: Vec<usize> = comparison
            .changes
            .iter()
            .enumerate()
            .filter(|(_, change)| section(change) == wanted)
            .map(|(index, _)| index)
            .collect();
        if !found.is_empty() {
            rows.push(Row::Section(wanted, found.len()));
            rows.extend(found.into_iter().map(Row::Change));
        }
    }
    if !comparison.by_hand.is_empty() {
        rows.push(Row::Section(Section::ByHand, comparison.by_hand.len()));
        rows.extend((0..comparison.by_hand.len()).map(Row::ByHand));
    }
    rows
}

/// What the canvas shows for a comparison.
fn marks_of(comparison: &Comparison, design: &Diagram) -> CanvasMarks {
    let mut marks = CanvasMarks::default();
    for change in &comparison.changes {
        match &change.what {
            What::Table { in_design: false } => {
                marks.only_in_database.push(change.label.clone());
                continue;
            }
            What::Column {
                in_design: false,
                name,
                ..
            } => marks
                .only_in_database
                .push(std::format!("{}.{name}", change.label)),
            _ => {}
        }
        let Some((id, table)) = change
            .table
            .and_then(|id| design.entities.get(&id).map(|table| (id, table)))
        else {
            continue;
        };
        let mark: &mut EntityMark = marks.entities.entry(id).or_default();
        match &change.what {
            What::Table { in_design: true } => mark.kind = Some(MarkKind::Added),
            What::TableName { .. } => mark.kind = Some(MarkKind::Changed),
            What::Column {
                in_design: true,
                name,
                ..
            } => {
                mark.columns.insert(name.clone(), MarkKind::Added);
            }
            What::ColumnName { column, .. }
            | What::ColumnType { column, .. }
            | What::ColumnNull { column, .. }
            | What::ColumnDefault { column, .. } => {
                if let Some(column) = table.column_data.get(column) {
                    mark.columns
                        .entry(column.name.clone())
                        .or_insert(MarkKind::Changed);
                }
            }
            _ => {}
        }
    }
    marks
}

impl ComparePanel {
    fn new(
        binding: LiveSourceBinding,
        live: Diagram,
        base: Option<&Diagram>,
        design: &Diagram,
        generation: u64,
    ) -> Self {
        let comparison = compare(base, design, &live);
        let take = comparison
            .changes
            .iter()
            .enumerate()
            .filter(|(_, change)| ticked_at_first(change, comparison.had_base))
            .map(|(index, _)| index)
            .collect();
        Self {
            rows: Arc::new(rows_of(&comparison)),
            binding,
            live,
            comparison,
            generation,
            take,
            settled: BTreeMap::new(),
            include_destructive: false,
            writing: false,
        }
    }

    fn is_empty(&self) -> bool {
        self.comparison.changes.is_empty() && self.comparison.by_hand.is_empty()
    }

    /// Compares again after an edit; every change that is still there keeps
    /// what the user picked for it.
    fn compare_again(&mut self, base: Option<&Diagram>, design: &Diagram, generation: u64) {
        self.generation = generation;
        let next = compare(base, design, &self.live);
        if next == self.comparison {
            return;
        }
        let old = std::mem::replace(&mut self.comparison, next);
        let take = std::mem::take(&mut self.take);
        let settled = std::mem::take(&mut self.settled);
        // Both lists are in the same order but for renamed tables, so the
        // search starts after the last match.
        let mut from = 0;
        for (index, change) in self.comparison.changes.iter().enumerate() {
            let (before, after) = old.changes.split_at(from);
            let found = after
                .iter()
                .position(|c| same_change(c, change))
                .map(|offset| from + offset)
                .or_else(|| before.iter().position(|c| same_change(c, change)));
            match found {
                Some(at) => {
                    from = at + 1;
                    if take.contains(&at) {
                        self.take.insert(index);
                    }
                    if let Some(decision) = settled.get(&at) {
                        self.settled.insert(index, *decision);
                    }
                }
                None if ticked_at_first(change, self.comparison.had_base) => {
                    self.take.insert(index);
                }
                None => {}
            }
        }
        self.rows = Arc::new(rows_of(&self.comparison));
    }

    fn decisions(&self) -> BTreeMap<usize, Decision> {
        let mut decisions = self.settled.clone();
        decisions.extend(
            self.take
                .iter()
                .map(|index| (*index, Decision::TakeDatabase)),
        );
        decisions
    }

    fn undecided(&self) -> usize {
        self.comparison.count(Side::Conflict) - self.settled.len()
    }

    /// Without a record of the last import the next one is written now, and
    /// that needs an answer for every difference.
    fn can_update(&self) -> bool {
        let anything = !self.take.is_empty() || !self.settled.is_empty();
        anything && (self.comparison.had_base || self.undecided() == 0)
    }

    fn keep_design(&self) -> BTreeSet<usize> {
        self.settled
            .iter()
            .filter(|(_, decision)| **decision == Decision::KeepDesign)
            .map(|(index, _)| *index)
            .collect()
    }

    fn can_script(&self) -> bool {
        !self.writing && (self.comparison.count(Side::Design) > 0 || !self.keep_design().is_empty())
    }

    fn conflicts(&self) -> Vec<usize> {
        self.comparison
            .changes
            .iter()
            .enumerate()
            .filter(|(_, change)| change.side == Side::Conflict)
            .map(|(index, _)| index)
            .collect()
    }
}

impl DiagramStudioHost {
    /// Shows how the open diagram differs from the database just read.
    pub fn present_refresh_result(&mut self, fresh_import: ImportResult, cx: &mut Context<Self>) {
        let (design, generation) = {
            let session = self.session.read(cx);
            (
                session.optimistic().clone(),
                session.optimistic_generation(),
            )
        };
        let live = match live_diagram(&fresh_import, &design) {
            Ok(live) => live,
            Err(CompareError::DialectMismatch) => {
                cx.emit(DiagramHostEvent::Status {
                    level: StatusLevel::Error,
                    message: text("workbench.schema_design.status.other_engine"),
                });
                return;
            }
        };
        let Some(binding) = self.source_binding.clone() else {
            return;
        };
        let panel = ComparePanel::new(binding, live, self.base.as_ref(), &design, generation);
        // What both sides agree on is known from now on, whatever is still
        // open; a dropped column that comes back would look like the design's
        // drop otherwise. A first base waits until everything is decided.
        if self.base.is_some() || panel.is_empty() {
            let resolved = resolve(
                self.base.as_ref(),
                &design,
                &panel.live,
                &panel.comparison,
                &BTreeMap::new(),
            );
            self.learn_base(resolved.base, cx);
        }
        if panel.is_empty() {
            let live_has_keys = panel
                .live
                .relationships
                .values()
                .any(|r| r.kind == RelationshipKind::ForeignKey);
            self.close_compare(cx);
            // An import does not read what foreign keys do on delete and update.
            let message = if live_has_keys {
                "workbench.schema_design.status.no_differences_but_key_rules"
            } else {
                "workbench.schema_design.status.no_differences"
            };
            cx.emit(DiagramHostEvent::Status {
                level: StatusLevel::Info,
                message: text(message),
            });
            return;
        }
        self.show_compare(panel, &design, cx);
    }

    fn show_compare(&mut self, panel: ComparePanel, design: &Diagram, cx: &mut Context<Self>) {
        let marks = marks_of(&panel.comparison, design);
        self.compare = Some(panel);
        self.canvas
            .update(cx, |canvas, cx| canvas.set_marks(Some(marks), cx));
        cx.notify();
    }

    /// Closes the panel. The marks go with it: they would soon be wrong.
    pub(in crate::app::diagram_host) fn close_compare(&mut self, cx: &mut Context<Self>) {
        if self.compare.take().is_some() {
            self.canvas
                .update(cx, |canvas, cx| canvas.set_marks(None, cx));
            cx.notify();
        }
    }

    /// Follows edits made while the panel is open.
    pub(in crate::app::diagram_host) fn follow_edits(&mut self, cx: &mut Context<Self>) {
        let Some(panel) = self.compare.as_mut() else {
            return;
        };
        let session = self.session.read(cx);
        let generation = session.optimistic_generation();
        if panel.generation == generation {
            return;
        }
        let design = session.optimistic();
        panel.compare_again(self.base.as_ref(), design, generation);
        let marks = marks_of(&panel.comparison, design);
        self.canvas
            .update(cx, |canvas, cx| canvas.set_marks(Some(marks), cx));
        cx.notify();
    }

    /// Remembers `base` as the database this diagram last saw.
    pub(in crate::app::diagram_host) fn set_base(&mut self, base: Diagram) {
        self.store_base(&base);
        self.base = Some(base);
        self.base_unsaved = false;
    }

    /// Like `set_base`, for a base that goes with edits nobody has saved yet.
    /// It is written together with them: a stored base that knows a table the
    /// stored diagram does not would make that table look dropped.
    fn learn_base(&mut self, base: Diagram, cx: &gpui::App) {
        let id = base.id;
        self.base = Some(base);
        // Another tab may have saved a newer design since. This base does not
        // go with that one and waits for the next save of this tab.
        self.base_unsaved = !self.saved.load(Ordering::SeqCst) || {
            let ours = self.session.read(cx).optimistic();
            self.repo
                .open(id)
                .is_ok_and(|stored| stored.document == *ours)
        };
        self.store_learned_base(id);
    }

    /// Writes the base after the diagram was saved. The stored one may be from
    /// another tab with a newer design, so "none" is written as well.
    pub(in crate::app::diagram_host) fn store_learned_base(&mut self, id: DiagramId) {
        if self.base_unsaved && self.saved.load(Ordering::SeqCst) {
            match &self.base {
                Some(base) => self.store_base(base),
                None => forget_database(id),
            }
            self.base_unsaved = false;
        }
    }

    fn store_base(&self, base: &Diagram) {
        let (schema_filter, table_filter) = self
            .source_binding
            .as_ref()
            .map(|b| (b.schema_filter.clone(), b.table_filter.clone()))
            .or_else(|| load_baseline(base.id).map(|b| (b.schema_filter, b.table_filter)))
            .unwrap_or_default();
        save_baseline(base.id, &Baseline::new(base, schema_filter, table_filter));
    }

    fn update_from_database(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.follow_edits(cx);
        let Some(panel) = self.compare.as_ref().filter(|panel| panel.can_update()) else {
            return;
        };
        let current = self.session.read(cx).optimistic().clone();
        let mut resolved = resolve(
            self.base.as_ref(),
            &current,
            &panel.live,
            &panel.comparison,
            &panel.decisions(),
        );
        let taken = panel
            .decisions()
            .values()
            .filter(|decision| **decision == Decision::TakeDatabase)
            .count();
        let binding = panel.binding.clone();
        let live = panel.live.clone();
        let include_destructive = panel.include_destructive;
        place_new_entities_preserving_layout(&mut resolved.design, &resolved.added);

        if resolved.design == current {
            self.learn_base(resolved.base, cx);
        } else {
            // Undo does not reach across the update, so the diagram as it is
            // now goes into its backups first.
            let kept = self
                .persist_diagram_cached(&current)
                .and_then(|()| self.repo.snapshot_now(current.id, &current).map(|_| ()))
                .and_then(|()| self.persist_diagram_cached(&resolved.design));
            if let Err(error) = kept {
                cx.emit(DiagramHostEvent::Status {
                    level: StatusLevel::Error,
                    message: format(
                        "workbench.schema_design.status.update_failed",
                        &[("error", &error)],
                    ),
                });
                return;
            }
            self.replace_diagram_with_source(
                resolved.design.clone(),
                Some(binding.clone()),
                None,
                window,
                cx,
            );
            self.set_base(resolved.base);
            self.mark_saved();
        }
        cx.emit(DiagramHostEvent::Status {
            level: StatusLevel::Success,
            message: format(
                "workbench.schema_design.status.updated",
                &[("count", &taken)],
            ),
        });

        let generation = self.session.read(cx).optimistic_generation();
        let mut next = ComparePanel::new(
            binding,
            live,
            self.base.as_ref(),
            &resolved.design,
            generation,
        );
        next.include_destructive = include_destructive;
        if next.is_empty() {
            self.close_compare(cx);
        } else {
            self.show_compare(next, &resolved.design, cx);
        }
    }

    fn request_migration(&mut self, cx: &mut Context<Self>) {
        self.follow_edits(cx);
        let design = self.session.read(cx).optimistic().clone();
        let Some(panel) = self.compare.as_mut().filter(|panel| panel.can_script()) else {
            return;
        };
        panel.writing = true;
        let request = MigrationRequest {
            binding: panel.binding.clone(),
            design,
            live: panel.live.clone(),
            comparison: panel.comparison.clone(),
            keep_design: panel.keep_design(),
            include_destructive: panel.include_destructive,
        };
        cx.emit(DiagramHostEvent::MigrationRequested(Arc::new(request)));
        cx.notify();
    }

    /// The script is open, or could not be written. `applied` are changes of
    /// `request` the database turned out to have already.
    pub(super) fn migration_answered(
        &mut self,
        request: &MigrationRequest,
        applied: &[usize],
        cx: &mut Context<Self>,
    ) {
        if let Some(panel) = self.compare.as_mut() {
            panel.writing = false;
            // Another comparison starts from what this one learned.
            panel.generation = u64::MAX;
        }
        let same_diagram = self.session.read(cx).optimistic().id == request.design.id;
        if same_diagram
            && !applied.is_empty()
            && let Some(mut base) = self.base.clone()
        {
            for change in applied
                .iter()
                .filter_map(|index| request.comparison.changes.get(*index))
            {
                mark_applied(&mut base, &request.design, change);
            }
            self.learn_base(base, cx);
        }
        self.follow_edits(cx);
        if self.compare.as_ref().is_some_and(ComparePanel::is_empty) {
            self.close_compare(cx);
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::build_import_result_from_metadata;
    use super::super::TEST_FOLDER;
    use super::*;
    use gpui::AppContext as _;
    use sqlly_diagram_model::{ColumnId, Dialect, EntityId};
    use sqlly_services::metadata::MetadataNode;
    use uuid::Uuid;

    fn change(side: Side, what: What) -> SchemaChange {
        SchemaChange {
            table: Some(EntityId::new(Uuid::from_u128(1))),
            live_table: None,
            label: "app.users".into(),
            side,
            what,
        }
    }

    fn column(in_design: bool, name: &str) -> What {
        What::Column {
            in_design,
            column: ColumnId::new(Uuid::from_u128(2)),
            name: name.into(),
        }
    }

    fn panel(changes: Vec<SchemaChange>, had_base: bool) -> ComparePanel {
        let comparison = Comparison {
            changes,
            had_base,
            ..Comparison::default()
        };
        ComparePanel {
            binding: LiveSourceBinding {
                connection_ref: None,
                database: "shop".into(),
                dialect: Dialect::Postgres,
                schema_filter: None,
                table_filter: None,
            },
            live: Diagram::new(
                DiagramId::new(Uuid::from_u128(9)),
                "shop",
                Dialect::Postgres,
            ),
            rows: Arc::new(rows_of(&comparison)),
            comparison,
            generation: 0,
            take: BTreeSet::new(),
            settled: BTreeMap::new(),
            include_destructive: false,
            writing: false,
        }
    }

    #[test]
    fn steps_that_lose_data_have_a_section_of_their_own() {
        let found = panel(
            vec![
                change(Side::Design, column(true, "added")),
                change(Side::Design, column(false, "dropped")),
                change(Side::Conflict, column(false, "both")),
            ],
            true,
        );
        assert_eq!(
            *found.rows,
            vec![
                Row::Section(Section::Both, 1),
                Row::Change(2),
                Row::Section(Section::Diagram, 1),
                Row::Change(0),
                Row::Section(Section::LosesData, 1),
                Row::Change(1),
            ]
        );
    }

    #[test]
    fn whole_tables_lost_columns_and_guesses_are_not_ticked() {
        for in_design in [false, true] {
            let table = change(Side::Database, What::Table { in_design });
            assert!(!ticked_at_first(&table, true));
        }
        let email = change(Side::Database, column(false, "email"));
        assert!(ticked_at_first(&email, true));
        assert!(!ticked_at_first(&email, false));
        let gone = change(Side::Database, column(true, "email"));
        assert!(!ticked_at_first(&gone, true));
        assert!(!ticked_at_first(
            &change(Side::Design, column(true, "email")),
            true
        ));
    }

    #[test]
    fn a_renamed_table_keeps_what_was_picked_for_it() {
        let before = change(Side::Database, column(false, "email"));
        let mut after = before.clone();
        after.label = "app.people".into();
        assert!(same_change(&before, &after));
        after.side = Side::Conflict;
        assert!(!same_change(&before, &after));
    }

    #[test]
    fn without_a_record_every_conflict_needs_an_answer() {
        let conflicts = vec![
            change(Side::Conflict, column(true, "a")),
            change(Side::Conflict, column(true, "b")),
        ];
        let mut unknown = panel(conflicts.clone(), false);
        unknown.settled.insert(0, Decision::KeepDesign);
        assert!(!unknown.can_update());
        unknown.settled.insert(1, Decision::TakeDatabase);
        assert!(unknown.can_update());
        assert_eq!(unknown.keep_design(), BTreeSet::from([0]));

        let mut known = panel(conflicts, true);
        assert!(!known.can_update() && !known.can_script());
        known.settled.insert(0, Decision::KeepDesign);
        assert!(known.can_update() && known.can_script());
    }

    fn blank_host(
        cx: &mut gpui::TestAppContext,
    ) -> (
        gpui::Entity<DiagramStudioHost>,
        &mut gpui::VisualTestContext,
    ) {
        cx.update(gpui_component::init);
        let (root, cx) = cx.add_window_view(|window, cx| {
            let host =
                cx.new(|cx| DiagramStudioHost::new_blank("shop", Dialect::Postgres, window, cx));
            gpui_component::Root::new(host, window, cx)
        });
        let host = cx.update(|_, cx| {
            let view = root.read(cx).view().clone();
            view.downcast::<DiagramStudioHost>().expect("a diagram")
        });
        (host, cx)
    }

    #[gpui::test]
    fn a_tab_saves_its_own_base_over_a_newer_one(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().expect("temp dir");
        TEST_FOLDER.set(Some(dir.path().to_path_buf()));
        let (host, cx) = blank_host(cx);
        host.update(cx, |host, cx| {
            let ours = host.session.read(cx).optimistic().clone();
            let mut newer = ours.clone();
            newer.name = "from the other tab".into();
            let scope = Some("sales".to_owned());
            for base in [Some(ours.clone()), None] {
                save_baseline(ours.id, &Baseline::new(&newer, scope.clone(), None));
                host.base.clone_from(&base);
                host.edited();
                host.after_activity(cx);
                let stored = || load_baseline(ours.id).expect("stored");
                assert!(stored().diagram.is_some_and(|d| d.name == newer.name));
                // The save hook sets this.
                host.saved.store(true, Ordering::SeqCst);
                host.after_activity(cx);
                assert_eq!(stored().diagram.map(|d| d.name), base.map(|d| d.name));
                assert_eq!(stored().schema_filter, scope);
            }
        });
        TEST_FOLDER.set(None);
    }

    #[gpui::test]
    fn a_base_is_only_stored_with_the_design_it_belongs_to(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().expect("temp dir");
        TEST_FOLDER.set(Some(dir.path().to_path_buf()));
        let (host, cx) = blank_host(cx);
        host.update(cx, |host, cx| {
            let ours = host.session.read(cx).optimistic().clone();
            let called = |name: &str| Diagram {
                name: name.into(),
                ..ours.clone()
            };
            let stored = || {
                let base = load_baseline(ours.id).and_then(|saved| saved.diagram);
                base.map(|d| d.name)
            };
            host.persist_diagram_cached(&ours).expect("saved");
            host.mark_saved();
            host.learn_base(called("first"), cx);
            assert_eq!(stored().as_deref(), Some("first"));

            let other_tab = called("a newer design");
            host.persist_diagram_cached(&other_tab).expect("saved");
            host.learn_base(called("second"), cx);
            host.after_activity(cx);
            assert_eq!(stored().as_deref(), Some("first"));
            assert!(host.base.as_ref().is_some_and(|d| d.name == "second"));
        });
        TEST_FOLDER.set(None);
    }

    #[gpui::test]
    fn a_comparison_with_differences_still_teaches_the_base(cx: &mut gpui::TestAppContext) {
        let (host, cx) = blank_host(cx);
        let database = |tables: &[&str]| {
            let tables: Vec<MetadataNode> = tables
                .iter()
                .map(|name| MetadataNode {
                    schema: Some("public".into()),
                    name: (*name).into(),
                    kind: sqlly_core::object_model::ObjectKind::Table,
                    detail: None,
                    partition_of: None,
                })
                .collect();
            build_import_result_from_metadata(
                "shop",
                Dialect::Postgres,
                None,
                None,
                None,
                &tables,
                &[],
                &[],
                &[],
            )
        };
        host.update(cx, |host, cx| {
            host.source_binding = Some(panel(Vec::new(), true).binding);
            // The design dropped `old`, and the database has done so too.
            let design = host.session.read(cx).optimistic().clone();
            host.base = Some(live_diagram(&database(&["old"]), &design).expect("same engine"));
            host.present_refresh_result(database(&["new"]), cx);
            assert!(host.compare.is_some(), "`new` is still open");
            let base = host.base.as_ref().expect("a base");
            assert!(base.entities.is_empty(), "{:?}", base.entities);

            host.base = None;
            host.present_refresh_result(database(&["new"]), cx);
            assert!(host.base.is_none(), "nothing decided, nothing known");
        });
    }

    #[gpui::test]
    fn unknown_key_rules_are_not_called_no_differences(cx: &mut gpui::TestAppContext) {
        use sqlly_services::metadata::{BulkColumnRow, ForeignKeyRow};
        let tables = ["users", "orders"].map(|name| MetadataNode {
            schema: Some("public".into()),
            name: name.into(),
            kind: sqlly_core::object_model::ObjectKind::Table,
            detail: None,
            partition_of: None,
        });
        let columns =
            [("users", "id"), ("orders", "user_id")].map(|(table, column)| BulkColumnRow {
                schema: "public".into(),
                object: table.into(),
                column: column.into(),
                type_name: Some("integer".into()),
                nullable: Some(false),
                is_identity: false,
            });
        let key = ForeignKeyRow {
            constraint_name: "fk_user".into(),
            from_schema: "public".into(),
            from_table: "orders".into(),
            from_column: "user_id".into(),
            to_schema: "public".into(),
            to_table: "users".into(),
            to_column: "id".into(),
        };
        let fresh = build_import_result_from_metadata(
            "shop",
            Dialect::Postgres,
            None,
            None,
            None,
            &tables,
            &columns,
            &[],
            &[key],
        );
        let id = DiagramId::new(Uuid::from_u128(9));
        let design = sqlly_diagram_introspection::materialize_diagram(&fresh, id, "shop").diagram;
        assert_eq!(design.relationships.len(), 1);

        cx.update(gpui_component::init);
        let (root, cx) = cx.add_window_view(|window, cx| {
            let host = cx.new(|cx| DiagramStudioHost::open_diagram(design, window, cx));
            gpui_component::Root::new(host, window, cx)
        });
        let host = cx.update(|_, cx| {
            let view = root.read(cx).view().clone();
            view.downcast::<DiagramStudioHost>().expect("a diagram")
        });
        let said = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let heard = said.clone();
        cx.update(|_, cx| {
            cx.subscribe(&host, move |_, event: &DiagramHostEvent, _| {
                if let DiagramHostEvent::Status { message, .. } = event {
                    heard.borrow_mut().push(message.clone());
                }
            })
            .detach();
        });
        host.update(cx, |host, cx| {
            host.source_binding = Some(panel(Vec::new(), true).binding);
            host.present_refresh_result(fresh, cx);
            assert!(host.compare.is_none(), "nothing to decide");
        });
        cx.run_until_parked();
        let said = said.borrow();
        assert_eq!(said.len(), 1, "{said:?}");
        assert_eq!(
            said[0],
            text("workbench.schema_design.status.no_differences_but_key_rules")
        );
    }

    #[gpui::test]
    fn what_an_unsaved_diagram_learned_waits_for_the_save(cx: &mut gpui::TestAppContext) {
        let (host, cx) = blank_host(cx);
        host.update(cx, |host, cx| {
            let base = host.session.read(cx).optimistic().clone();
            host.learn_base(base, cx);
            host.after_activity(cx);
            assert!(host.base.is_some() && host.base_unsaved);
            host.saved.store(true, Ordering::SeqCst);
            host.after_activity(cx);
            assert!(!host.base_unsaved);
        });
    }
}
