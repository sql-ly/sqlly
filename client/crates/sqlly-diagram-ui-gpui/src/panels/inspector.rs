//! The right panel: properties inspector for the active [`InspectorTarget`]
//! (`Entity`, `Relationship`, `Area`, `Note`, or `CustomType`) (Spec §9).
//! Every control comes from `gpui-component`, every string from `sqlly_i18n`,
//! and every mutation stages an undoable command batch through [`commands`].

use std::collections::{BTreeMap, HashSet};

use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, Hsla, InteractiveElement as _,
    IntoElement as _, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_component::{ActiveTheme, Disableable as _, IconName, Selectable as _, Sizable as _};
use sqlly_diagram_client::{DiagramSession, SessionState};
use sqlly_diagram_model::{
    Area, AreaId, Cardinality, Column, ColumnId, ConstraintId, ConstraintKind, CustomType,
    CustomTypeKind, DefaultExpr, DisplayMode, EntityId, EntityKind, GenerationKind, IndexId,
    LogicalPx, Note, NoteId, Point as ModelPoint, ReferentialAction, Relationship, RelationshipId,
    RelationshipKind, Rgba8, SchemaId, TypeId,
};

use super::{InspectorTarget, PanelEvent, commands, fmt, text};
use crate::panels::toolbar::Clock;

/// Color swatch presets shared by Entity, Area and Note inspectors.
const COLOR_PRESETS: [Rgba8; 7] = [
    Rgba8::new(59, 130, 246, 255),  // Blue
    Rgba8::new(16, 185, 129, 255),  // Emerald
    Rgba8::new(245, 158, 11, 255),  // Amber
    Rgba8::new(239, 68, 68, 255),   // Red
    Rgba8::new(139, 92, 246, 255),  // Violet
    Rgba8::new(20, 184, 166, 255),  // Teal
    Rgba8::new(100, 116, 139, 255), // Slate
];

/// Default world offset when duplicating an entity from the inspector.
const DUPLICATE_OFFSET: ModelPoint = ModelPoint {
    x: LogicalPx(32 * 16),
    y: LogicalPx(32 * 16),
};

/// Which inline editor a column row carries.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum EditorKind {
    Name,
    Type,
    Default,
    Comment,
}

/// Cached single-line input bound to `owner` with its last-synced model value.
struct CachedInput<Id> {
    owner: Id,
    state: Entity<InputState>,
    synced_value: String,
}

/// Cached multi-line textarea bound to `owner` with its last-synced model value.
struct CachedTextarea<Id> {
    owner: Id,
    state: Entity<TextareaState>,
    synced_value: String,
}

/// Lightweight `Copy` snapshot of one column row for `render_entity` (avoids
/// cloning `Column` structs on every render).
#[derive(Copy, Clone)]
struct ColumnRowMeta {
    id: ColumnId,
    nullable: bool,
    is_identity: bool,
    is_pk: bool,
    is_unique: bool,
}

/// The right panel: properties inspector for the active selection/target.
pub struct InspectorPanel {
    session: Entity<DiagramSession>,
    clock: Clock,
    /// Explicitly chosen target (e.g. clicking an Area, Note or Custom Type).
    /// When `None`, resolves from the session's entity/relationship selection.
    explicit_target: Option<InspectorTarget>,
    /// Last resolved target whose editors are currently cached.
    active_target: Option<InspectorTarget>,
    /// Echo guard while programmatically updating `InputState` / `TextareaState`.
    syncing: bool,
    /// Entity owning `column_editors`.
    column_editors_owner: Option<EntityId>,
    /// Per-column inline editors `(state, synced_value)`, created lazily and reused.
    column_editors: BTreeMap<(ColumnId, EditorKind), (Entity<InputState>, String)>,
    /// Entity-level editors keyed by entity id.
    name_editor: Option<CachedInput<EntityId>>,
    entity_comment_editor: Option<CachedInput<EntityId>>,
    entity_definition_editor: Option<CachedTextarea<EntityId>>,
    check_expr_editor: Option<CachedInput<EntityId>>,
    /// Relationship constraint-name editor.
    rel_name_editor: Option<CachedInput<RelationshipId>>,
    /// Area name editor.
    area_name_editor: Option<CachedInput<AreaId>>,
    /// Note text editor.
    note_text_editor: Option<CachedTextarea<NoteId>>,
    /// Custom type editors.
    type_name_editor: Option<CachedInput<TypeId>>,
    type_def_editor: Option<CachedTextarea<TypeId>>,
}

impl EventEmitter<PanelEvent> for InspectorPanel {}

impl InspectorPanel {
    /// An inspector over a session and the host clock. `window` is required
    /// because the editors are stateful.
    #[must_use]
    pub fn new(
        session: Entity<DiagramSession>,
        clock: Clock,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Self {
        Self {
            session,
            clock,
            explicit_target: None,
            active_target: None,
            syncing: false,
            column_editors_owner: None,
            column_editors: BTreeMap::new(),
            name_editor: None,
            entity_comment_editor: None,
            entity_definition_editor: None,
            check_expr_editor: None,
            rel_name_editor: None,
            area_name_editor: None,
            note_text_editor: None,
            type_name_editor: None,
            type_def_editor: None,
        }
    }

    /// Sets or clears an explicit inspector target (e.g. Area, Note, CustomType,
    /// Relationship, or Entity). Clearing returns to automatic selection tracking.
    pub fn set_target(&mut self, target: Option<InspectorTarget>, cx: &mut Context<Self>) {
        if self.explicit_target != target {
            self.explicit_target = target;
            let resolved = self.target(cx);
            if resolved != self.active_target {
                self.active_target = resolved;
                self.clear_all_editors();
            }
            cx.notify();
        }
    }

    /// Synchronizes the inspector with the current session target: drops cached
    /// editors ONLY when the inspected target actually changed, preserving
    /// existing `InputState` entities across edits to the same object.
    pub fn sync_target(&mut self, cx: &mut Context<Self>) {
        let resolved = self.target(cx);
        if resolved != self.active_target {
            self.active_target = resolved;
            self.clear_all_editors();
        }
        cx.notify();
    }

    /// Resolves the effective inspector target: explicit target (if still present
    /// in the optimistic document), else last selected entity, else last selected
    /// relationship.
    #[must_use]
    pub fn target(&self, cx: &App) -> Option<InspectorTarget> {
        let session = self.session.read(cx);
        let diagram = session.optimistic();
        if let Some(explicit) = self.explicit_target {
            let exists = match explicit {
                InspectorTarget::Entity(id) => diagram.entities.contains_key(&id),
                InspectorTarget::Relationship(id) => diagram.relationships.contains_key(&id),
                InspectorTarget::Area(id) => diagram.areas.contains_key(&id),
                InspectorTarget::Note(id) => diagram.notes.contains_key(&id),
                InspectorTarget::CustomType(id) => diagram.custom_types.contains_key(&id),
            };
            if exists {
                return Some(explicit);
            }
        }
        if let Some(&entity_id) = session.view().selection.last()
            && diagram.entities.contains_key(&entity_id)
        {
            return Some(InspectorTarget::Entity(entity_id));
        }
        if let Some(&rel_id) = session.view().selected_relationships.last()
            && diagram.relationships.contains_key(&rel_id)
        {
            return Some(InspectorTarget::Relationship(rel_id));
        }
        None
    }

    fn clear_all_editors(&mut self) -> bool {
        let mut changed = false;
        if self.name_editor.take().is_some() {
            changed = true;
        }
        if self.entity_comment_editor.take().is_some() {
            changed = true;
        }
        if self.entity_definition_editor.take().is_some() {
            changed = true;
        }
        if self.check_expr_editor.take().is_some() {
            changed = true;
        }
        if !self.column_editors.is_empty() {
            self.column_editors.clear();
            changed = true;
        }
        self.column_editors_owner = None;
        if self.rel_name_editor.take().is_some() {
            changed = true;
        }
        if self.area_name_editor.take().is_some() {
            changed = true;
        }
        if self.note_text_editor.take().is_some() {
            changed = true;
        }
        if self.type_name_editor.take().is_some() {
            changed = true;
        }
        if self.type_def_editor.take().is_some() {
            changed = true;
        }
        changed
    }

    /// Drop any active editors (the studio calls this when the selection
    /// changes so a stale editor never lingers over another entity).
    pub fn cancel_edits(&mut self, cx: &mut Context<Self>) {
        if self.clear_all_editors() {
            cx.notify();
        }
    }

    /// The entity the inspector shows: the selection's last member.
    #[must_use]
    pub fn selected_entity(&self, cx: &App) -> Option<EntityId> {
        self.session.read(cx).view().selection.last().copied()
    }

    /// A snapshot of the selected entity's columns, in canonical order.
    #[must_use]
    pub fn columns(&self, cx: &App) -> Vec<Column> {
        self.with_selected(cx, |entity| {
            entity
                .columns
                .iter()
                .filter_map(|id| entity.column_data.get(id).cloned())
                .collect()
        })
        .unwrap_or_default()
    }

    /// A snapshot of the selected entity's constraints (canonical order).
    #[must_use]
    pub fn constraints(&self, cx: &App) -> Vec<sqlly_diagram_model::Constraint> {
        self.with_selected(cx, |entity| entity.constraints.values().cloned().collect())
            .unwrap_or_default()
    }

    /// A snapshot of the selected entity's secondary indexes.
    #[must_use]
    pub fn indexes(&self, cx: &App) -> Vec<sqlly_diagram_model::Index> {
        self.with_selected(cx, |entity| entity.indexes.values().cloned().collect())
            .unwrap_or_default()
    }

    fn with_selected<R>(
        &self,
        cx: &App,
        f: impl FnOnce(&sqlly_diagram_model::Entity) -> R,
    ) -> Option<R> {
        let session = self.session.read(cx);
        let id = session.view().selection.last().copied()?;
        session.optimistic().entities.get(&id).map(f)
    }

    fn stage(
        &mut self,
        result: Result<commands::StagedSubmission, commands::StageError>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(submission) => cx.emit(PanelEvent::Staged(submission)),
            Err(error) => cx.emit(PanelEvent::ActionFailed(stage_failed_message(&error))),
        }
    }

    fn with_session<R>(
        &self,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut DiagramSession) -> R,
    ) -> R {
        let session = self.session.clone();
        session.update(cx, |session, _cx| f(session))
    }

    // ---- entity actions ----------------------------------------------------

    fn rename_entity(&mut self, entity: EntityId, name: String, cx: &mut Context<Self>) {
        let trimmed = name.trim().to_owned();
        if trimmed.is_empty() {
            return;
        }
        let now = (self.clock)();
        let result = self.with_session(cx, |session| {
            commands::stage_rename_entity(session, entity, trimmed, now)
        });
        self.stage(result, cx);
    }

    fn duplicate_entity(&mut self, entity: EntityId, cx: &mut Context<Self>) {
        let now = (self.clock)();
        let result = self.with_session(cx, |session| {
            commands::stage_duplicate_entities(session, &[entity], DUPLICATE_OFFSET, now)
        });
        self.stage(result, cx);
    }

    fn cycle_entity_schema(&mut self, entity: EntityId, cx: &mut Context<Self>) {
        let next_schema: Option<SchemaId> = {
            let diagram = self.session.read(cx).optimistic();
            let current = diagram.entities.get(&entity).map(|e| e.schema);
            let ids: Vec<SchemaId> = diagram.schemas.keys().copied().collect();
            if ids.len() < 2 {
                None
            } else {
                current.and_then(|cur| {
                    let idx = ids.iter().position(|s| *s == cur).unwrap_or(0);
                    ids.get((idx + 1) % ids.len()).copied()
                })
            }
        };
        let Some(schema) = next_schema else {
            return;
        };
        let now = (self.clock)();
        let result = self.with_session(cx, |session| {
            commands::stage_change_entity_schema(session, entity, schema, now)
        });
        self.stage(result, cx);
    }

    fn toggle_entity_display_mode(&mut self, entity: EntityId, cx: &mut Context<Self>) {
        let current = self
            .session
            .read(cx)
            .optimistic()
            .layout
            .display_modes
            .get(&entity)
            .copied()
            .unwrap_or(DisplayMode::Expanded);
        let next = match current {
            DisplayMode::Expanded => DisplayMode::Compact,
            DisplayMode::Compact => DisplayMode::Expanded,
        };
        let now = (self.clock)();
        let result = self.with_session(cx, |session| {
            commands::stage_set_entity_display_mode(session, entity, next, now)
        });
        self.stage(result, cx);
    }

    fn set_entity_color(&mut self, entity: EntityId, color: Option<Rgba8>, cx: &mut Context<Self>) {
        let now = (self.clock)();
        let result = self.with_session(cx, |session| {
            commands::stage_set_entity_color(session, entity, color, now)
        });
        self.stage(result, cx);
    }

    fn set_entity_comment(&mut self, entity: EntityId, comment: String, cx: &mut Context<Self>) {
        let now = (self.clock)();
        let result = self.with_session(cx, |session| {
            commands::stage_set_entity_comment(session, entity, Some(comment), now)
        });
        self.stage(result, cx);
    }

    fn set_entity_definition(&mut self, entity: EntityId, def: String, cx: &mut Context<Self>) {
        let now = (self.clock)();
        let result = self.with_session(cx, |session| {
            commands::stage_set_entity_definition(session, entity, Some(def), now)
        });
        self.stage(result, cx);
    }

    // ---- column actions ----------------------------------------------------

    fn rename_column(
        &mut self,
        entity: EntityId,
        column: ColumnId,
        name: String,
        cx: &mut Context<Self>,
    ) {
        let trimmed = name.trim().to_owned();
        if trimmed.is_empty() {
            return;
        }
        let now = (self.clock)();
        let result = self.with_session(cx, |session| {
            commands::stage_rename_column(session, entity, column, trimmed, now)
        });
        self.stage(result, cx);
    }

    fn retype_column(
        &mut self,
        entity: EntityId,
        column: ColumnId,
        raw_type: String,
        cx: &mut Context<Self>,
    ) {
        let trimmed = raw_type.trim().to_owned();
        if trimmed.is_empty() {
            return;
        }
        let now = (self.clock)();
        let result = self.with_session(cx, |session| {
            commands::stage_set_column_type(session, entity, column, trimmed, now)
        });
        self.stage(result, cx);
    }

    fn set_column_default(
        &mut self,
        entity: EntityId,
        column: ColumnId,
        default_expr: String,
        cx: &mut Context<Self>,
    ) {
        let now = (self.clock)();
        let result = self.with_session(cx, |session| {
            commands::stage_set_column_default(session, entity, column, Some(default_expr), now)
        });
        self.stage(result, cx);
    }

    fn set_column_comment(
        &mut self,
        entity: EntityId,
        column: ColumnId,
        comment: String,
        cx: &mut Context<Self>,
    ) {
        let now = (self.clock)();
        let result = self.with_session(cx, |session| {
            commands::stage_set_column_comment(session, entity, column, Some(comment), now)
        });
        self.stage(result, cx);
    }

    fn set_nullable(
        &mut self,
        entity: EntityId,
        column: ColumnId,
        nullable: bool,
        cx: &mut Context<Self>,
    ) {
        let now = (self.clock)();
        let result = self.with_session(cx, |session| {
            commands::stage_set_column_nullable(session, entity, column, nullable, now)
        });
        self.stage(result, cx);
    }

    fn reorder_column(
        &mut self,
        entity: EntityId,
        column: ColumnId,
        delta: isize,
        cx: &mut Context<Self>,
    ) {
        let now = (self.clock)();
        let result = self.with_session(cx, |session| {
            commands::stage_reorder_column(session, entity, column, delta, now)
        });
        self.stage(result, cx);
    }

    fn toggle_column_pk(&mut self, entity: EntityId, column: ColumnId, cx: &mut Context<Self>) {
        let now = (self.clock)();
        let result = self.with_session(cx, |session| {
            commands::stage_toggle_column_pk(session, entity, column, now)
        });
        self.stage(result, cx);
    }

    fn toggle_column_unique(&mut self, entity: EntityId, column: ColumnId, cx: &mut Context<Self>) {
        let now = (self.clock)();
        let result = self.with_session(cx, |session| {
            commands::stage_toggle_column_unique(session, entity, column, now)
        });
        self.stage(result, cx);
    }

    fn toggle_column_identity(
        &mut self,
        entity: EntityId,
        column: ColumnId,
        cx: &mut Context<Self>,
    ) {
        let now = (self.clock)();
        let result = self.with_session(cx, |session| {
            commands::stage_toggle_column_identity(session, entity, column, now)
        });
        self.stage(result, cx);
    }

    fn delete_column(&mut self, entity: EntityId, column: ColumnId, cx: &mut Context<Self>) {
        let now = (self.clock)();
        let result = self.with_session(cx, |session| {
            commands::stage_delete_column(session, entity, column, now)
        });
        self.column_editors.remove(&(column, EditorKind::Name));
        self.column_editors.remove(&(column, EditorKind::Type));
        self.column_editors.remove(&(column, EditorKind::Default));
        self.column_editors.remove(&(column, EditorKind::Comment));
        self.stage(result, cx);
    }

    fn add_column(&mut self, entity: EntityId, cx: &mut Context<Self>) {
        let now = (self.clock)();
        let result = self.with_session(cx, |session| {
            commands::stage_add_column(session, entity, now)
        });
        self.stage(result, cx);
    }

    fn add_index(&mut self, entity: EntityId, cx: &mut Context<Self>) {
        let now = (self.clock)();
        let result = self.with_session(cx, |session| {
            commands::stage_add_index(session, entity, now)
        });
        self.stage(result, cx);
    }

    fn add_unique_constraint(&mut self, entity: EntityId, cx: &mut Context<Self>) {
        let now = (self.clock)();
        let result = self.with_session(cx, |session| {
            commands::stage_add_unique_constraint(session, entity, now)
        });
        self.stage(result, cx);
    }

    fn add_check_constraint(
        &mut self,
        entity: EntityId,
        expression: String,
        cx: &mut Context<Self>,
    ) {
        let trimmed = expression.trim().to_owned();
        if trimmed.is_empty() {
            return;
        }
        let now = (self.clock)();
        let result = self.with_session(cx, |session| {
            commands::stage_add_check_constraint(session, entity, trimmed, now)
        });
        self.check_expr_editor = None;
        self.stage(result, cx);
    }

    fn delete_index(&mut self, entity: EntityId, index: IndexId, cx: &mut Context<Self>) {
        let now = (self.clock)();
        let result = self.with_session(cx, |session| {
            commands::stage_delete_index(session, entity, index, now)
        });
        self.stage(result, cx);
    }

    fn delete_constraint(
        &mut self,
        entity: EntityId,
        constraint: ConstraintId,
        cx: &mut Context<Self>,
    ) {
        let now = (self.clock)();
        let result = self.with_session(cx, |session| {
            commands::stage_delete_constraint(session, entity, constraint, now)
        });
        self.stage(result, cx);
    }

    fn stage_delete_entity(&mut self, entity: EntityId, cx: &mut Context<Self>) {
        let now = (self.clock)();
        let result = self.with_session(cx, |session| {
            commands::stage_delete_entity(session, entity, now)
        });
        self.stage(result, cx);
    }

    // ---- relationship / area / note / custom type actions ------------------

    fn update_relationship(&mut self, rel: Relationship, cx: &mut Context<Self>) {
        let now = (self.clock)();
        let result = self.with_session(cx, |session| {
            commands::stage_update_relationship(session, rel, now)
        });
        self.stage(result, cx);
    }

    fn delete_relationship(&mut self, id: RelationshipId, cx: &mut Context<Self>) {
        let now = (self.clock)();
        let result = self.with_session(cx, |session| {
            commands::stage_delete_relationship(session, id, now)
        });
        self.explicit_target = None;
        self.stage(result, cx);
    }

    fn update_area(&mut self, area: Area, cx: &mut Context<Self>) {
        let now = (self.clock)();
        let result = self.with_session(cx, |session| {
            commands::stage_update_area(session, area, now)
        });
        self.stage(result, cx);
    }

    fn delete_area(&mut self, id: AreaId, cx: &mut Context<Self>) {
        let now = (self.clock)();
        let result = self.with_session(cx, |session| commands::stage_delete_area(session, id, now));
        self.explicit_target = None;
        self.stage(result, cx);
    }

    fn update_note(&mut self, note: Note, cx: &mut Context<Self>) {
        let now = (self.clock)();
        let result = self.with_session(cx, |session| {
            commands::stage_update_note(session, note, now)
        });
        self.stage(result, cx);
    }

    fn delete_note(&mut self, id: NoteId, cx: &mut Context<Self>) {
        let now = (self.clock)();
        let result = self.with_session(cx, |session| commands::stage_delete_note(session, id, now));
        self.explicit_target = None;
        self.stage(result, cx);
    }

    fn update_custom_type(&mut self, ct: CustomType, cx: &mut Context<Self>) {
        let now = (self.clock)();
        let result = self.with_session(cx, |session| {
            commands::stage_update_custom_type(session, ct, now)
        });
        self.stage(result, cx);
    }

    fn delete_custom_type(&mut self, id: TypeId, cx: &mut Context<Self>) {
        let now = (self.clock)();
        let result = self.with_session(cx, |session| {
            commands::stage_delete_custom_type(session, id, now)
        });
        self.explicit_target = None;
        self.stage(result, cx);
    }

    // ---- lazy editor builders ----------------------------------------------

    fn sync_input_value(
        state: &Entity<InputState>,
        synced_value: &mut String,
        model_value: &str,
        syncing: &mut bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if synced_value.as_str() != model_value {
            synced_value.clear();
            synced_value.push_str(model_value);
            if state.read(cx).value().as_ref() != model_value {
                *syncing = true;
                state.update(cx, |inp, cx| {
                    inp.set_value(model_value.to_owned(), window, cx);
                });
                *syncing = false;
            }
        }
    }

    fn sync_textarea_value(
        state: &Entity<TextareaState>,
        synced_value: &mut String,
        model_value: &str,
        syncing: &mut bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if synced_value.as_str() != model_value {
            synced_value.clear();
            synced_value.push_str(model_value);
            if state.read(cx).value().as_ref() != model_value {
                *syncing = true;
                state.update(cx, |inp, cx| {
                    inp.set_value(model_value.to_owned(), window, cx);
                });
                *syncing = false;
            }
        }
    }

    fn ensure_name_editor(
        &mut self,
        entity_id: EntityId,
        model_name: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(cached) = self.name_editor.as_mut().filter(|c| c.owner == entity_id) {
            if let Some(next_val) = model_name {
                let state = cached.state.clone();
                Self::sync_input_value(
                    &state,
                    &mut cached.synced_value,
                    &next_val,
                    &mut self.syncing,
                    window,
                    cx,
                );
            }
            return self
                .name_editor
                .as_ref()
                .expect("name_editor present")
                .state
                .clone();
        }
        let initial = model_name.unwrap_or_default();
        let input = cx.new(|cx| InputState::new(window, cx).default_value(initial.clone()));
        let watch = input.clone();
        cx.subscribe_in(
            &input,
            window,
            move |this, _state, event: &InputEvent, _window, cx| {
                if this.syncing {
                    return;
                }
                if let InputEvent::PressEnter { .. } = event {
                    let value = watch.read(cx).value().to_string();
                    this.rename_entity(entity_id, value, cx);
                }
            },
        )
        .detach();
        self.name_editor = Some(CachedInput {
            owner: entity_id,
            state: input.clone(),
            synced_value: initial,
        });
        input
    }

    fn ensure_entity_comment_editor(
        &mut self,
        entity_id: EntityId,
        model_comment: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(cached) = self
            .entity_comment_editor
            .as_mut()
            .filter(|c| c.owner == entity_id)
        {
            if let Some(next_val) = model_comment {
                let state = cached.state.clone();
                Self::sync_input_value(
                    &state,
                    &mut cached.synced_value,
                    &next_val,
                    &mut self.syncing,
                    window,
                    cx,
                );
            }
            return self
                .entity_comment_editor
                .as_ref()
                .expect("entity_comment_editor present")
                .state
                .clone();
        }
        let initial = model_comment.unwrap_or_default();
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(text("diagram_studio.panels.inspector.comment_placeholder"))
                .default_value(initial.clone())
        });
        let watch = input.clone();
        cx.subscribe_in(
            &input,
            window,
            move |this, _state, event: &InputEvent, _window, cx| {
                if this.syncing {
                    return;
                }
                if let InputEvent::PressEnter { .. } = event {
                    let value = watch.read(cx).value().to_string();
                    this.set_entity_comment(entity_id, value, cx);
                }
            },
        )
        .detach();
        self.entity_comment_editor = Some(CachedInput {
            owner: entity_id,
            state: input.clone(),
            synced_value: initial,
        });
        input
    }

    fn ensure_entity_definition_editor(
        &mut self,
        entity_id: EntityId,
        model_def: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<TextareaState> {
        if let Some(cached) = self
            .entity_definition_editor
            .as_mut()
            .filter(|c| c.owner == entity_id)
        {
            if let Some(next_val) = model_def {
                let state = cached.state.clone();
                Self::sync_textarea_value(
                    &state,
                    &mut cached.synced_value,
                    &next_val,
                    &mut self.syncing,
                    window,
                    cx,
                );
            }
            return self
                .entity_definition_editor
                .as_ref()
                .expect("entity_definition_editor present")
                .state
                .clone();
        }
        let initial = model_def.unwrap_or_default();
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder(text(
                    "diagram_studio.panels.inspector.definition_placeholder",
                ))
                .default_value(initial.clone())
        });
        self.entity_definition_editor = Some(CachedTextarea {
            owner: entity_id,
            state: input.clone(),
            synced_value: initial,
        });
        input
    }

    fn ensure_check_expr_editor(
        &mut self,
        entity_id: EntityId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(cached) = self
            .check_expr_editor
            .as_ref()
            .filter(|c| c.owner == entity_id)
        {
            return cached.state.clone();
        }
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(text(
                "diagram_studio.panels.inspector.check_expression_placeholder",
            ))
        });
        let watch = input.clone();
        cx.subscribe_in(
            &input,
            window,
            move |this, _state, event: &InputEvent, _window, cx| {
                if this.syncing {
                    return;
                }
                if let InputEvent::PressEnter { .. } = event {
                    let value = watch.read(cx).value().to_string();
                    this.add_check_constraint(entity_id, value, cx);
                }
            },
        )
        .detach();
        self.check_expr_editor = Some(CachedInput {
            owner: entity_id,
            state: input.clone(),
            synced_value: String::new(),
        });
        input
    }

    fn upsert_column_editor(
        &mut self,
        entity: EntityId,
        column_id: ColumnId,
        kind: EditorKind,
        model_value: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some((state, synced_value)) = self.column_editors.get_mut(&(column_id, kind)) {
            let state = state.clone();
            Self::sync_input_value(
                &state,
                synced_value,
                &model_value,
                &mut self.syncing,
                window,
                cx,
            );
            return;
        }
        let placeholder = match kind {
            EditorKind::Default => Some(text(
                "diagram_studio.panels.inspector.column_default_placeholder",
            )),
            EditorKind::Comment => Some(text(
                "diagram_studio.panels.inspector.column_comment_placeholder",
            )),
            EditorKind::Name | EditorKind::Type => None,
        };
        let input = cx.new(|cx| {
            let mut state = InputState::new(window, cx).default_value(model_value.clone());
            if let Some(ph) = placeholder {
                state = state.placeholder(ph);
            }
            state
        });
        let watch = input.clone();
        cx.subscribe_in(
            &input,
            window,
            move |this, _state, event: &InputEvent, _window, cx| {
                if this.syncing {
                    return;
                }
                if let InputEvent::PressEnter { .. } = event {
                    let value = watch.read(cx).value().to_string();
                    match kind {
                        EditorKind::Name => this.rename_column(entity, column_id, value, cx),
                        EditorKind::Type => this.retype_column(entity, column_id, value, cx),
                        EditorKind::Default => {
                            this.set_column_default(entity, column_id, value, cx);
                        }
                        EditorKind::Comment => {
                            this.set_column_comment(entity, column_id, value, cx);
                        }
                    }
                }
            },
        )
        .detach();
        self.column_editors
            .insert((column_id, kind), (input, model_value));
    }

    fn ensure_rel_name_editor(
        &mut self,
        rel_id: RelationshipId,
        model_constraint_name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(cached) = self.rel_name_editor.as_mut().filter(|c| c.owner == rel_id) {
            let state = cached.state.clone();
            Self::sync_input_value(
                &state,
                &mut cached.synced_value,
                model_constraint_name,
                &mut self.syncing,
                window,
                cx,
            );
            return state;
        }
        let initial = model_constraint_name.to_owned();
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(text(
                    "diagram_studio.panels.inspector.relationship_constraint_placeholder",
                ))
                .default_value(initial.clone())
        });
        let watch = input.clone();
        cx.subscribe_in(
            &input,
            window,
            move |this, _state, event: &InputEvent, _window, cx| {
                if this.syncing {
                    return;
                }
                if let InputEvent::PressEnter { .. } = event {
                    let val = watch.read(cx).value().trim().to_owned();
                    let current = this
                        .session
                        .read(cx)
                        .optimistic()
                        .relationships
                        .get(&rel_id)
                        .cloned();
                    if let Some(mut updated) = current {
                        updated.constraint_name = (!val.is_empty()).then_some(val);
                        this.update_relationship(updated, cx);
                    }
                }
            },
        )
        .detach();
        self.rel_name_editor = Some(CachedInput {
            owner: rel_id,
            state: input.clone(),
            synced_value: initial,
        });
        input
    }

    fn ensure_area_name_editor(
        &mut self,
        area_id: AreaId,
        model_name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(cached) = self
            .area_name_editor
            .as_mut()
            .filter(|c| c.owner == area_id)
        {
            let state = cached.state.clone();
            Self::sync_input_value(
                &state,
                &mut cached.synced_value,
                model_name,
                &mut self.syncing,
                window,
                cx,
            );
            return state;
        }
        let initial = model_name.to_owned();
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(text(
                    "diagram_studio.panels.inspector.area_name_placeholder",
                ))
                .default_value(initial.clone())
        });
        let watch = input.clone();
        cx.subscribe_in(
            &input,
            window,
            move |this, _state, event: &InputEvent, _window, cx| {
                if this.syncing {
                    return;
                }
                if let InputEvent::PressEnter { .. } = event {
                    let val = watch.read(cx).value().trim().to_owned();
                    if val.is_empty() {
                        return;
                    }
                    let current = this
                        .session
                        .read(cx)
                        .optimistic()
                        .areas
                        .get(&area_id)
                        .cloned();
                    if let Some(mut updated) = current {
                        updated.name = val;
                        this.update_area(updated, cx);
                    }
                }
            },
        )
        .detach();
        self.area_name_editor = Some(CachedInput {
            owner: area_id,
            state: input.clone(),
            synced_value: initial,
        });
        input
    }

    fn ensure_note_text_editor(
        &mut self,
        note_id: NoteId,
        model_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<TextareaState> {
        if let Some(cached) = self
            .note_text_editor
            .as_mut()
            .filter(|c| c.owner == note_id)
        {
            let state = cached.state.clone();
            Self::sync_textarea_value(
                &state,
                &mut cached.synced_value,
                model_text,
                &mut self.syncing,
                window,
                cx,
            );
            return state;
        }
        let initial = model_text.to_owned();
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder(text(
                    "diagram_studio.panels.inspector.note_text_placeholder",
                ))
                .default_value(initial.clone())
        });
        self.note_text_editor = Some(CachedTextarea {
            owner: note_id,
            state: input.clone(),
            synced_value: initial,
        });
        input
    }

    fn ensure_type_editors(
        &mut self,
        type_id: TypeId,
        model_name: &str,
        model_def: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Entity<InputState>, Entity<TextareaState>) {
        let name_input = if let Some(cached) = self
            .type_name_editor
            .as_mut()
            .filter(|c| c.owner == type_id)
        {
            let state = cached.state.clone();
            Self::sync_input_value(
                &state,
                &mut cached.synced_value,
                model_name,
                &mut self.syncing,
                window,
                cx,
            );
            state
        } else {
            let initial = model_name.to_owned();
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(text(
                        "diagram_studio.panels.inspector.type_name_placeholder",
                    ))
                    .default_value(initial.clone())
            });
            let watch = input.clone();
            cx.subscribe_in(
                &input,
                window,
                move |this, _state, event: &InputEvent, _window, cx| {
                    if this.syncing {
                        return;
                    }
                    if let InputEvent::PressEnter { .. } = event {
                        let val = watch.read(cx).value().trim().to_owned();
                        if val.is_empty() {
                            return;
                        }
                        let current = this
                            .session
                            .read(cx)
                            .optimistic()
                            .custom_types
                            .get(&type_id)
                            .cloned();
                        if let Some(mut updated) = current {
                            updated.name = val;
                            this.update_custom_type(updated, cx);
                        }
                    }
                },
            )
            .detach();
            self.type_name_editor = Some(CachedInput {
                owner: type_id,
                state: input.clone(),
                synced_value: initial,
            });
            input
        };
        let def_input =
            if let Some(cached) = self.type_def_editor.as_mut().filter(|c| c.owner == type_id) {
                let state = cached.state.clone();
                Self::sync_textarea_value(
                    &state,
                    &mut cached.synced_value,
                    model_def,
                    &mut self.syncing,
                    window,
                    cx,
                );
                state
            } else {
                let initial = model_def.to_owned();
                let input = cx.new(|cx| {
                    TextareaState::new(window, cx)
                        .placeholder(text(
                            "diagram_studio.panels.inspector.type_definition_placeholder",
                        ))
                        .default_value(initial.clone())
                });
                self.type_def_editor = Some(CachedTextarea {
                    owner: type_id,
                    state: input.clone(),
                    synced_value: initial,
                });
                input
            };
        (name_input, def_input)
    }
}

/// A stable element id for a model id (see `entity_list::element_key`).
pub(crate) fn column_key<D: std::convert::Into<uuid::Uuid> + Copy>(id: D) -> usize {
    let uuid: uuid::Uuid = id.into();
    uuid.as_u128() as usize
}

/// A constraint kind's catalog key.
fn constraint_kind_key(kind: &ConstraintKind) -> &'static str {
    match kind {
        ConstraintKind::PrimaryKey => "diagram_studio.panels.inspector.constraint_kind_pk",
        ConstraintKind::ForeignKey { .. } => "diagram_studio.panels.inspector.constraint_kind_fk",
        ConstraintKind::Unique => "diagram_studio.panels.inspector.constraint_kind_unique",
        ConstraintKind::Check => "diagram_studio.panels.inspector.constraint_kind_check",
    }
}

fn rel_kind_key(kind: RelationshipKind) -> &'static str {
    match kind {
        RelationshipKind::ForeignKey => "diagram_studio.panels.inspector.rel_kind_fk",
        RelationshipKind::Logical => "diagram_studio.panels.inspector.rel_kind_logical",
        RelationshipKind::Dependency => "diagram_studio.panels.inspector.rel_kind_dependency",
    }
}

fn next_rel_kind(kind: RelationshipKind) -> RelationshipKind {
    match kind {
        RelationshipKind::ForeignKey => RelationshipKind::Logical,
        RelationshipKind::Logical => RelationshipKind::Dependency,
        RelationshipKind::Dependency => RelationshipKind::ForeignKey,
    }
}

fn rel_cardinality_key(card: Cardinality) -> &'static str {
    match card {
        Cardinality::OneToOne => "diagram_studio.panels.inspector.rel_card_one_to_one",
        Cardinality::OneToMany => "diagram_studio.panels.inspector.rel_card_one_to_many",
        Cardinality::ManyToOne => "diagram_studio.panels.inspector.rel_card_many_to_one",
        Cardinality::ManyToMany => "diagram_studio.panels.inspector.rel_card_many_to_many",
    }
}

fn next_cardinality(card: Cardinality) -> Cardinality {
    match card {
        Cardinality::OneToOne => Cardinality::OneToMany,
        Cardinality::OneToMany => Cardinality::ManyToOne,
        Cardinality::ManyToOne => Cardinality::ManyToMany,
        Cardinality::ManyToMany => Cardinality::OneToOne,
    }
}

fn ref_action_key(action: Option<ReferentialAction>) -> &'static str {
    match action {
        None => "diagram_studio.panels.inspector.action_none",
        Some(ReferentialAction::NoAction) => "diagram_studio.panels.inspector.action_no_action",
        Some(ReferentialAction::Cascade) => "diagram_studio.panels.inspector.action_cascade",
        Some(ReferentialAction::SetNull) => "diagram_studio.panels.inspector.action_set_null",
        Some(ReferentialAction::Restrict) => "diagram_studio.panels.inspector.action_restrict",
        Some(ReferentialAction::SetDefault) => "diagram_studio.panels.inspector.action_set_default",
    }
}

fn next_ref_action(action: Option<ReferentialAction>) -> Option<ReferentialAction> {
    match action {
        None => Some(ReferentialAction::NoAction),
        Some(ReferentialAction::NoAction) => Some(ReferentialAction::Cascade),
        Some(ReferentialAction::Cascade) => Some(ReferentialAction::SetNull),
        Some(ReferentialAction::SetNull) => Some(ReferentialAction::Restrict),
        Some(ReferentialAction::Restrict) | Some(ReferentialAction::SetDefault) => None,
    }
}

fn type_kind_key(kind: CustomTypeKind) -> &'static str {
    match kind {
        CustomTypeKind::Enum => "diagram_studio.panels.inspector.type_kind_enum",
        CustomTypeKind::Domain => "diagram_studio.panels.inspector.type_kind_domain",
        CustomTypeKind::Composite => "diagram_studio.panels.inspector.type_kind_composite",
        CustomTypeKind::Opaque => "diagram_studio.panels.inspector.type_kind_opaque",
    }
}

fn next_type_kind(kind: CustomTypeKind) -> CustomTypeKind {
    match kind {
        CustomTypeKind::Enum => CustomTypeKind::Domain,
        CustomTypeKind::Domain => CustomTypeKind::Composite,
        CustomTypeKind::Composite => CustomTypeKind::Opaque,
        CustomTypeKind::Opaque => CustomTypeKind::Enum,
    }
}

fn rgba_to_hsla(c: Rgba8) -> Hsla {
    gpui::Rgba {
        r: f32::from(c.r) / 255.0,
        g: f32::from(c.g) / 255.0,
        b: f32::from(c.b) / 255.0,
        a: f32::from(c.a) / 255.0,
    }
    .into()
}

fn stage_failed_message(error: &commands::StageError) -> String {
    let detail = error
        .code()
        .map(str::to_owned)
        .unwrap_or_else(|| "stale-selection".to_owned());
    fmt(
        "diagram_studio.panels.io.action_failed",
        &[("error", detail.as_str())],
    )
}

impl Render for InspectorPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl gpui::IntoElement {
        let state = self.session.read(cx).state();
        if state == SessionState::Disconnected {
            return div().id("inspector-panel").into_any_element();
        }
        let target = self.target(cx);
        if target != self.active_target {
            self.active_target = target;
            self.clear_all_editors();
        }
        let Some(target) = target else {
            return self.render_no_selection(cx);
        };
        match target {
            InspectorTarget::Entity(entity_id) => self.render_entity(entity_id, window, cx),
            InspectorTarget::Relationship(rel_id) => self.render_relationship(rel_id, window, cx),
            InspectorTarget::Area(area_id) => self.render_area(area_id, window, cx),
            InspectorTarget::Note(note_id) => self.render_note(note_id, window, cx),
            InspectorTarget::CustomType(type_id) => self.render_custom_type(type_id, window, cx),
        }
    }
}

impl InspectorPanel {
    fn render_no_selection(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        div()
            .id("inspector-panel")
            .flex()
            .flex_col()
            .flex_1()
            .items_center()
            .justify_center()
            .bg(cx.theme().background)
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(cx.theme().muted_foreground)
                    .child(text("diagram_studio.panels.inspector.no_selection")),
            )
            .into_any_element()
    }

    fn panel_shell(&self, cx: &Context<Self>) -> gpui::Stateful<gpui::Div> {
        div()
            .id("inspector-panel")
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .overflow_y_scroll()
            .px(px(8.0))
            .py(px(6.0))
            .gap(px(8.0))
            .bg(cx.theme().background)
    }

    fn render_entity(
        &mut self,
        entity_id: EntityId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        if self.column_editors_owner != Some(entity_id) {
            self.column_editors.clear();
            self.column_editors_owner = Some(entity_id);
        }

        // Single borrowed pass over `session.optimistic()` — zero full `Entity`,
        // `Column`, `Constraint`, or `Index` struct clones. Only strings whose
        // cached editor is absent or out-of-date are allocated.
        struct EntitySnapshot {
            schema_name: String,
            schema_count: usize,
            display_mode: DisplayMode,
            current_color: Option<Rgba8>,
            is_view: bool,
            name_update: Option<String>,
            comment_update: Option<String>,
            def_update: Option<String>,
            columns: Vec<ColumnRowMeta>,
            pending_col_updates: Vec<(ColumnId, EditorKind, String)>,
            constraints: Vec<(ConstraintId, Option<SharedString>, &'static str, usize)>,
            indexes: Vec<(IndexId, SharedString, usize, bool)>,
        }

        let snap = {
            let session = self.session.read(cx);
            let diagram = session.optimistic();
            let Some(entity) = diagram.entities.get(&entity_id) else {
                return self.render_no_selection(cx);
            };
            let schema_name = diagram
                .schemas
                .get(&entity.schema)
                .map_or_else(|| "—".to_owned(), |s| s.name.clone());
            let schema_count = diagram.schemas.len();
            let display_mode = diagram
                .layout
                .display_modes
                .get(&entity_id)
                .copied()
                .unwrap_or(DisplayMode::Expanded);
            let current_color = diagram.layout.entity_colors.get(&entity_id).copied();
            let is_view = matches!(entity.kind, EntityKind::View | EntityKind::MaterializedView);

            let name_update = match self.name_editor.as_ref().filter(|c| c.owner == entity_id) {
                Some(cached) if cached.synced_value == entity.name => None,
                _ => Some(entity.name.clone()),
            };
            let comment_str = entity.comment.as_deref().unwrap_or("");
            let comment_update = match self
                .entity_comment_editor
                .as_ref()
                .filter(|c| c.owner == entity_id)
            {
                Some(cached) if cached.synced_value == comment_str => None,
                _ => Some(comment_str.to_owned()),
            };
            let def_update = if is_view {
                let def_str = entity.definition.as_deref().unwrap_or("");
                match self
                    .entity_definition_editor
                    .as_ref()
                    .filter(|c| c.owner == entity_id)
                {
                    Some(cached) if cached.synced_value == def_str => None,
                    _ => Some(def_str.to_owned()),
                }
            } else {
                None
            };

            let pk_columns: HashSet<ColumnId> = entity
                .constraints
                .values()
                .filter(|c| c.kind == ConstraintKind::PrimaryKey)
                .flat_map(|c| c.columns.iter().copied())
                .collect();
            let unique_single_columns: HashSet<ColumnId> = entity
                .constraints
                .values()
                .filter(|c| c.kind == ConstraintKind::Unique && c.columns.len() == 1)
                .filter_map(|c| c.columns.first().copied())
                .collect();

            let mut columns = Vec::with_capacity(entity.columns.len());
            let mut pending_col_updates = Vec::new();
            for &col_id in &entity.columns {
                let Some(col) = entity.column_data.get(&col_id) else {
                    continue;
                };
                columns.push(ColumnRowMeta {
                    id: col_id,
                    nullable: col.nullable,
                    is_identity: col.generation == Some(GenerationKind::Identity),
                    is_pk: pk_columns.contains(&col_id),
                    is_unique: unique_single_columns.contains(&col_id),
                });

                let default_str = match &col.default {
                    Some(DefaultExpr::Literal(v) | DefaultExpr::Expression(v)) => v.as_str(),
                    None => "",
                };
                let col_comment_str = col.comment.as_deref().unwrap_or("");
                for (kind, val) in [
                    (EditorKind::Name, col.name.as_str()),
                    (EditorKind::Type, col.raw_type.as_str()),
                    (EditorKind::Default, default_str),
                    (EditorKind::Comment, col_comment_str),
                ] {
                    let up_to_date = self
                        .column_editors
                        .get(&(col_id, kind))
                        .is_some_and(|(_, synced)| synced.as_str() == val);
                    if !up_to_date {
                        pending_col_updates.push((col_id, kind, val.to_owned()));
                    }
                }
            }

            let constraints: Vec<(ConstraintId, Option<SharedString>, &'static str, usize)> =
                entity
                    .constraints
                    .values()
                    .map(|c| {
                        (
                            c.id,
                            c.name.as_ref().map(|n| SharedString::from(n.clone())),
                            constraint_kind_key(&c.kind),
                            c.columns.len(),
                        )
                    })
                    .collect();

            let indexes: Vec<(IndexId, SharedString, usize, bool)> = entity
                .indexes
                .values()
                .map(|i| {
                    (
                        i.id,
                        SharedString::from(i.name.clone()),
                        i.keys.len(),
                        i.unique,
                    )
                })
                .collect();

            EntitySnapshot {
                schema_name,
                schema_count,
                display_mode,
                current_color,
                is_view,
                name_update,
                comment_update,
                def_update,
                columns,
                pending_col_updates,
                constraints,
                indexes,
            }
        };

        // Prune column editors for any columns that were removed.
        if self.column_editors.len() > snap.columns.len() * 4 {
            let live_cols: HashSet<ColumnId> = snap.columns.iter().map(|c| c.id).collect();
            self.column_editors
                .retain(|(col_id, _), _| live_cols.contains(col_id));
        }

        // Apply only missing/changed column editor values.
        for (col_id, kind, val) in snap.pending_col_updates {
            self.upsert_column_editor(entity_id, col_id, kind, val, window, cx);
        }

        let host = cx.entity();
        let name_editor = self.ensure_name_editor(entity_id, snap.name_update, window, cx);
        let comment_editor =
            self.ensure_entity_comment_editor(entity_id, snap.comment_update, window, cx);
        let check_editor = self.ensure_check_expr_editor(entity_id, window, cx);
        let def_editor = if snap.is_view {
            Some(self.ensure_entity_definition_editor(entity_id, snap.def_update, window, cx))
        } else {
            None
        };

        let mut panel = self.panel_shell(cx);

        // Name row: editor + Duplicate + Delete.
        let dup_host = host.clone();
        let delete_host = host.clone();
        let name_row = div()
            .id("inspector-name-row")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .child(div().flex_1().child(Input::new(&name_editor).small()))
            .child(
                Button::new("inspector-duplicate-entity")
                    .icon(IconName::Copy)
                    .xsmall()
                    .ghost()
                    .on_click(move |_ev, _window, app| {
                        dup_host.update(app, |this, cx| this.duplicate_entity(entity_id, cx));
                    })
                    .tooltip(text("diagram_studio.panels.inspector.duplicate_entity")),
            )
            .child(
                Button::new("inspector-delete-entity")
                    .icon(IconName::Delete)
                    .xsmall()
                    .ghost()
                    .on_click(move |_ev, _window, app| {
                        delete_host.update(app, |this, cx| this.stage_delete_entity(entity_id, cx));
                    })
                    .tooltip(text("diagram_studio.panels.inspector.delete_entity")),
            );
        panel = panel.child(name_row);

        // Schema cycler + Display mode toggle.
        let schema_host = host.clone();
        let mode_host = host.clone();
        let mode_label = match snap.display_mode {
            DisplayMode::Expanded => text("diagram_studio.panels.inspector.display_mode_expanded"),
            DisplayMode::Compact => text("diagram_studio.panels.inspector.display_mode_compact"),
        };
        panel = panel.child(
            div()
                .id("inspector-entity-meta-row")
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(
                    Button::new("inspector-entity-schema")
                        .label(fmt(
                            "diagram_studio.panels.inspector.schema_label",
                            &[("schema", snap.schema_name.as_str())],
                        ))
                        .xsmall()
                        .outline()
                        .disabled(snap.schema_count < 2)
                        .on_click(move |_ev, _window, app| {
                            schema_host
                                .update(app, |this, cx| this.cycle_entity_schema(entity_id, cx));
                        }),
                )
                .child(
                    Button::new("inspector-entity-display-mode")
                        .label(mode_label)
                        .xsmall()
                        .outline()
                        .selected(snap.display_mode == DisplayMode::Compact)
                        .on_click(move |_ev, _window, app| {
                            mode_host.update(app, |this, cx| {
                                this.toggle_entity_display_mode(entity_id, cx);
                            });
                        }),
                ),
        );

        // Color swatches + Clear.
        panel = panel.child(self.render_color_swatches(
            "inspector-entity-color",
            snap.current_color,
            true,
            {
                let host = host.clone();
                move |color, app| {
                    host.update(app, |this, cx| this.set_entity_color(entity_id, color, cx));
                }
            },
            cx,
        ));

        // Entity comment.
        panel = panel.child(
            div()
                .id("inspector-entity-comment")
                .child(Input::new(&comment_editor).small()),
        );

        // View / MaterializedView SQL definition.
        if let Some(def_input) = def_editor {
            let def_host = host.clone();
            let def_watch = def_input.clone();
            panel = panel
                .child(section_header(
                    "inspector-definition-header",
                    &text("diagram_studio.panels.inspector.definition_header"),
                    cx,
                ))
                .child(
                    div()
                        .id("inspector-entity-definition")
                        .h(px(72.0))
                        .child(Textarea::new(&def_input).h_full()),
                )
                .child(action_button(
                    "inspector-apply-definition",
                    text("diagram_studio.panels.inspector.apply_definition"),
                    move |_ev, _window, app| {
                        let val = def_watch.read(app).value().to_string();
                        def_host.update(app, |this, cx| {
                            this.set_entity_definition(entity_id, val, cx);
                        });
                    },
                ));
        }

        // Columns.
        panel = panel.child(section_header(
            "inspector-columns-header",
            &text("diagram_studio.panels.inspector.columns_header"),
            cx,
        ));
        let col_count = snap.columns.len();
        for (idx, column) in snap.columns.iter().copied().enumerate() {
            panel = panel.child(self.render_column_row(entity_id, column, idx, col_count, cx));
        }
        panel = panel.child(action_button(
            "inspector-add-column",
            text("diagram_studio.panels.inspector.add_column"),
            {
                let host = host.clone();
                move |_ev, _window, app| host.update(app, |this, cx| this.add_column(entity_id, cx))
            },
        ));

        // Constraints.
        panel = panel.child(section_header(
            "inspector-constraints-header",
            &text("diagram_studio.panels.inspector.constraints_header"),
            cx,
        ));
        for (constraint_id, maybe_name, kind_key, col_len) in snap.constraints {
            let title = maybe_name.unwrap_or_else(|| {
                SharedString::from(text("diagram_studio.panels.inspector.unnamed_constraint"))
            });
            let summary = fmt(
                "diagram_studio.panels.inspector.constraint_summary",
                &[
                    ("kind", text(kind_key).as_str()),
                    ("columns", &col_len.to_string()),
                ],
            );
            let constraint_host = host.clone();
            panel = panel.child(
                div()
                    .id(("inspector-constraint", column_key(constraint_id)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .w_full()
                    .min_w_0()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(12.0))
                            .child(title),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(11.0))
                            .text_color(cx.theme().muted_foreground)
                            .child(summary),
                    )
                    .child(
                        Button::new(("inspector-delete-constraint", column_key(constraint_id)))
                            .icon(IconName::Close)
                            .xsmall()
                            .ghost()
                            .on_click(move |_ev, _window, app| {
                                constraint_host.update(app, |this, cx| {
                                    this.delete_constraint(entity_id, constraint_id, cx);
                                });
                            }),
                    ),
            );
        }
        let check_host = host.clone();
        let check_watch = check_editor.clone();
        panel = panel
            .child(action_button(
                "inspector-add-constraint",
                text("diagram_studio.panels.inspector.add_constraint"),
                {
                    let host = host.clone();
                    move |_ev, _window, app| {
                        host.update(app, |this, cx| this.add_unique_constraint(entity_id, cx))
                    }
                },
            ))
            .child(
                div()
                    .id("inspector-add-check-row")
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .child(div().flex_1().child(Input::new(&check_editor).small()))
                    .child(action_button(
                        "inspector-add-check-constraint",
                        text("diagram_studio.panels.inspector.add_check_constraint"),
                        move |_ev, _window, app| {
                            let expr = check_watch.read(app).value().to_string();
                            check_host.update(app, |this, cx| {
                                this.add_check_constraint(entity_id, expr, cx);
                            });
                        },
                    )),
            );

        // Indexes.
        panel = panel.child(section_header(
            "inspector-indexes-header",
            &text("diagram_studio.panels.inspector.indexes_header"),
            cx,
        ));
        for (index_id, index_name, key_len, is_unique) in snap.indexes {
            let summary = fmt(
                "diagram_studio.panels.inspector.index_summary",
                &[
                    ("keys", &key_len.to_string()),
                    ("unique", if is_unique { "*" } else { "" }),
                ],
            );
            let index_host = host.clone();
            panel = panel.child(
                div()
                    .id(("inspector-index", column_key(index_id)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .text_size(px(12.0))
                            .child(index_name),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(cx.theme().muted_foreground)
                            .child(summary),
                    )
                    .child(
                        Button::new(("inspector-delete-index", column_key(index_id)))
                            .icon(IconName::Close)
                            .xsmall()
                            .ghost()
                            .on_click(move |_ev, _window, app| {
                                index_host.update(app, |this, cx| {
                                    this.delete_index(entity_id, index_id, cx);
                                });
                            }),
                    ),
            );
        }
        panel = panel.child(action_button(
            "inspector-add-index",
            text("diagram_studio.panels.inspector.add_index"),
            {
                let host = host.clone();
                move |_ev, _window, app| host.update(app, |this, cx| this.add_index(entity_id, cx))
            },
        ));

        panel.into_any_element()
    }

    fn render_column_row(
        &self,
        entity: EntityId,
        column: ColumnRowMeta,
        index: usize,
        total: usize,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let column_id = column.id;
        let name_input = &self.column_editors[&(column_id, EditorKind::Name)].0;
        let type_input = &self.column_editors[&(column_id, EditorKind::Type)].0;
        let def_input = &self.column_editors[&(column_id, EditorKind::Default)].0;
        let comment_input = &self.column_editors[&(column_id, EditorKind::Comment)].0;
        let host = cx.entity();
        let up_host = host.clone();
        let down_host = host.clone();
        let checkbox_host = host.clone();
        let pk_host = host.clone();
        let uq_host = host.clone();
        let id_host = host.clone();
        let delete_host = host;

        div()
            .id(("inspector-column-row", column_key(column_id)))
            .flex()
            .flex_col()
            .gap(px(4.0))
            .p(px(4.0))
            .rounded(px(4.0))
            .border_1()
            .border_color(cx.theme().border.opacity(0.6))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .child(
                        Button::new(("inspector-column-up", column_key(column_id)))
                            .icon(IconName::ArrowUp)
                            .xsmall()
                            .ghost()
                            .disabled(index == 0)
                            .on_click(move |_ev, _window, app| {
                                up_host.update(app, |this, cx| {
                                    this.reorder_column(entity, column_id, -1, cx);
                                });
                            })
                            .tooltip(text("diagram_studio.panels.inspector.column_move_up")),
                    )
                    .child(
                        Button::new(("inspector-column-down", column_key(column_id)))
                            .icon(IconName::ArrowDown)
                            .xsmall()
                            .ghost()
                            .disabled(index + 1 >= total)
                            .on_click(move |_ev, _window, app| {
                                down_host.update(app, |this, cx| {
                                    this.reorder_column(entity, column_id, 1, cx);
                                });
                            })
                            .tooltip(text("diagram_studio.panels.inspector.column_move_down")),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(name_input).small()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .max_w(px(90.0))
                            .child(Input::new(type_input).small()),
                    )
                    .child(
                        Button::new(("inspector-delete-column", column_key(column_id)))
                            .icon(IconName::Close)
                            .xsmall()
                            .ghost()
                            .on_click(move |_ev, _window, app| {
                                delete_host.update(app, |this, cx| {
                                    this.delete_column(entity, column_id, cx);
                                });
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(4.0))
                    .child(
                        Checkbox::new(("inspector-column-nullable", column_key(column_id)))
                            .checked(column.nullable)
                            .label(text("diagram_studio.panels.inspector.nullable_label"))
                            .on_click(move |checked: &bool, _window, app| {
                                checkbox_host.update(app, |this, cx| {
                                    this.set_nullable(entity, column_id, *checked, cx);
                                });
                            }),
                    )
                    .child(
                        Button::new(("inspector-column-pk", column_key(column_id)))
                            .label(text("diagram_studio.panels.inspector.column_pk"))
                            .xsmall()
                            .outline()
                            .selected(column.is_pk)
                            .on_click(move |_ev, _window, app| {
                                pk_host.update(app, |this, cx| {
                                    this.toggle_column_pk(entity, column_id, cx);
                                });
                            }),
                    )
                    .child(
                        Button::new(("inspector-column-unique", column_key(column_id)))
                            .label(text("diagram_studio.panels.inspector.column_unique"))
                            .xsmall()
                            .outline()
                            .selected(column.is_unique)
                            .on_click(move |_ev, _window, app| {
                                uq_host.update(app, |this, cx| {
                                    this.toggle_column_unique(entity, column_id, cx);
                                });
                            }),
                    )
                    .child(
                        Button::new(("inspector-column-identity", column_key(column_id)))
                            .label(text("diagram_studio.panels.inspector.column_identity"))
                            .xsmall()
                            .outline()
                            .selected(column.is_identity)
                            .on_click(move |_ev, _window, app| {
                                id_host.update(app, |this, cx| {
                                    this.toggle_column_identity(entity, column_id, cx);
                                });
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .child(div().flex_1().child(Input::new(def_input).small()))
                    .child(div().flex_1().child(Input::new(comment_input).small())),
            )
            .into_any_element()
    }

    fn render_relationship(
        &mut self,
        rel_id: RelationshipId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let (
            rel_kind,
            rel_cardinality,
            rel_on_delete,
            rel_on_update,
            constraint_name,
            endpoint_summary,
            pairs_summary,
        ) = {
            let session = self.session.read(cx);
            let diagram = session.optimistic();
            let Some(rel) = diagram.relationships.get(&rel_id) else {
                return self.render_no_selection(cx);
            };
            let src_ent = diagram.entities.get(&rel.source_entity);
            let tgt_ent = diagram.entities.get(&rel.target_entity);
            let src_name = src_ent.map_or("?", |e| e.name.as_str());
            let tgt_name = tgt_ent.map_or("?", |e| e.name.as_str());
            let endpoint_summary = format!("{src_name} → {tgt_name}");
            let pairs: Vec<String> = rel
                .column_pairs
                .iter()
                .map(|(s, t)| {
                    let sc = src_ent
                        .and_then(|e| e.column_data.get(s))
                        .map_or("?", |c| c.name.as_str());
                    let tc = tgt_ent
                        .and_then(|e| e.column_data.get(t))
                        .map_or("?", |c| c.name.as_str());
                    format!("{sc} → {tc}")
                })
                .collect();
            (
                rel.kind,
                rel.cardinality,
                rel.on_delete,
                rel.on_update,
                rel.constraint_name.clone().unwrap_or_default(),
                endpoint_summary,
                pairs,
            )
        };

        let name_input = self.ensure_rel_name_editor(rel_id, &constraint_name, window, cx);
        let host = cx.entity();
        let kind_host = host.clone();
        let card_host = host.clone();
        let del_action_host = host.clone();
        let upd_action_host = host.clone();
        let delete_host = host;

        let mut panel = self.panel_shell(cx);
        panel = panel
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(section_header(
                        "inspector-rel-header",
                        &text("diagram_studio.panels.inspector.relationship_header"),
                        cx,
                    ))
                    .child(
                        Button::new("inspector-delete-relationship")
                            .icon(IconName::Delete)
                            .xsmall()
                            .ghost()
                            .on_click(move |_ev, _window, app| {
                                delete_host
                                    .update(app, |this, cx| this.delete_relationship(rel_id, cx));
                            })
                            .tooltip(text("diagram_studio.panels.inspector.delete_relationship")),
                    ),
            )
            .child(
                div()
                    .id("inspector-rel-endpoints")
                    .text_size(px(12.0))
                    .child(SharedString::from(endpoint_summary)),
            );

        for (i, pair) in pairs_summary.into_iter().enumerate() {
            panel = panel.child(
                div()
                    .id(("inspector-rel-pair", i))
                    .text_size(px(11.0))
                    .text_color(cx.theme().muted_foreground)
                    .child(SharedString::from(pair)),
            );
        }

        panel = panel
            .child(
                Button::new("inspector-rel-kind")
                    .label(fmt(
                        "diagram_studio.panels.inspector.relationship_kind_label",
                        &[("kind", text(rel_kind_key(rel_kind)).as_str())],
                    ))
                    .xsmall()
                    .ghost()
                    .on_click(move |_ev, _window, app| {
                        kind_host.update(app, |this, cx| {
                            if let Some(mut updated) = this
                                .session
                                .read(cx)
                                .optimistic()
                                .relationships
                                .get(&rel_id)
                                .cloned()
                            {
                                updated.kind = next_rel_kind(updated.kind);
                                this.update_relationship(updated, cx);
                            }
                        });
                    }),
            )
            .child(
                Button::new("inspector-rel-cardinality")
                    .label(fmt(
                        "diagram_studio.panels.inspector.relationship_cardinality_label",
                        &[(
                            "cardinality",
                            text(rel_cardinality_key(rel_cardinality)).as_str(),
                        )],
                    ))
                    .xsmall()
                    .ghost()
                    .on_click(move |_ev, _window, app| {
                        card_host.update(app, |this, cx| {
                            if let Some(mut updated) = this
                                .session
                                .read(cx)
                                .optimistic()
                                .relationships
                                .get(&rel_id)
                                .cloned()
                            {
                                updated.cardinality = next_cardinality(updated.cardinality);
                                this.update_relationship(updated, cx);
                            }
                        });
                    }),
            )
            .child(
                Button::new("inspector-rel-on-delete")
                    .label(fmt(
                        "diagram_studio.panels.inspector.on_delete_label",
                        &[("action", text(ref_action_key(rel_on_delete)).as_str())],
                    ))
                    .xsmall()
                    .ghost()
                    .on_click(move |_ev, _window, app| {
                        del_action_host.update(app, |this, cx| {
                            if let Some(mut updated) = this
                                .session
                                .read(cx)
                                .optimistic()
                                .relationships
                                .get(&rel_id)
                                .cloned()
                            {
                                updated.on_delete = next_ref_action(updated.on_delete);
                                this.update_relationship(updated, cx);
                            }
                        });
                    }),
            )
            .child(
                Button::new("inspector-rel-on-update")
                    .label(fmt(
                        "diagram_studio.panels.inspector.on_update_label",
                        &[("action", text(ref_action_key(rel_on_update)).as_str())],
                    ))
                    .xsmall()
                    .ghost()
                    .on_click(move |_ev, _window, app| {
                        upd_action_host.update(app, |this, cx| {
                            if let Some(mut updated) = this
                                .session
                                .read(cx)
                                .optimistic()
                                .relationships
                                .get(&rel_id)
                                .cloned()
                            {
                                updated.on_update = next_ref_action(updated.on_update);
                                this.update_relationship(updated, cx);
                            }
                        });
                    }),
            )
            .child(
                div()
                    .id("inspector-rel-constraint-name")
                    .child(Input::new(&name_input).small()),
            );

        panel.into_any_element()
    }

    fn render_area(
        &mut self,
        area_id: AreaId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let (area_name, area_color, area_collapsed, member_count) = {
            let session = self.session.read(cx);
            let Some(area) = session.optimistic().areas.get(&area_id) else {
                return self.render_no_selection(cx);
            };
            (
                area.name.clone(),
                area.color,
                area.collapsed,
                area.members.len(),
            )
        };
        let name_input = self.ensure_area_name_editor(area_id, &area_name, window, cx);
        let host = cx.entity();
        let collapse_host = host.clone();
        let delete_host = host.clone();

        self.panel_shell(cx)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(section_header(
                        "inspector-area-header",
                        &text("diagram_studio.panels.inspector.area_header"),
                        cx,
                    ))
                    .child(
                        Button::new("inspector-delete-area")
                            .icon(IconName::Delete)
                            .xsmall()
                            .ghost()
                            .on_click(move |_ev, _window, app| {
                                delete_host.update(app, |this, cx| this.delete_area(area_id, cx));
                            })
                            .tooltip(text("diagram_studio.panels.inspector.delete_area")),
                    ),
            )
            .child(div().child(Input::new(&name_input).small()))
            .child(self.render_color_swatches(
                "inspector-area-color",
                Some(area_color),
                false,
                move |color, app| {
                    if let Some(rgba) = color {
                        host.update(app, |this, cx| {
                            if let Some(mut updated) = this
                                .session
                                .read(cx)
                                .optimistic()
                                .areas
                                .get(&area_id)
                                .cloned()
                            {
                                updated.color = rgba;
                                this.update_area(updated, cx);
                            }
                        });
                    }
                },
                cx,
            ))
            .child(
                Checkbox::new("inspector-area-collapsed")
                    .checked(area_collapsed)
                    .label(text("diagram_studio.panels.inspector.area_collapsed"))
                    .on_click(move |checked: &bool, _window, app| {
                        let checked = *checked;
                        collapse_host.update(app, |this, cx| {
                            if let Some(mut updated) = this
                                .session
                                .read(cx)
                                .optimistic()
                                .areas
                                .get(&area_id)
                                .cloned()
                            {
                                updated.collapsed = checked;
                                this.update_area(updated, cx);
                            }
                        });
                    }),
            )
            .child(
                div()
                    .id("inspector-area-members")
                    .text_size(px(11.0))
                    .text_color(cx.theme().muted_foreground)
                    .child(fmt(
                        "diagram_studio.panels.inspector.area_members_count",
                        &[("count", &member_count.to_string())],
                    )),
            )
            .into_any_element()
    }

    fn render_note(
        &mut self,
        note_id: NoteId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let (note_text, note_color) = {
            let session = self.session.read(cx);
            let Some(note) = session.optimistic().notes.get(&note_id) else {
                return self.render_no_selection(cx);
            };
            (note.text.clone(), note.style.color)
        };
        let text_input = self.ensure_note_text_editor(note_id, &note_text, window, cx);
        let host = cx.entity();
        let apply_host = host.clone();
        let delete_host = host.clone();
        let text_watch = text_input.clone();

        self.panel_shell(cx)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(section_header(
                        "inspector-note-header",
                        &text("diagram_studio.panels.inspector.note_header"),
                        cx,
                    ))
                    .child(
                        Button::new("inspector-delete-note")
                            .icon(IconName::Delete)
                            .xsmall()
                            .ghost()
                            .on_click(move |_ev, _window, app| {
                                delete_host.update(app, |this, cx| this.delete_note(note_id, cx));
                            })
                            .tooltip(text("diagram_studio.panels.inspector.delete_note")),
                    ),
            )
            .child(
                div()
                    .id("inspector-note-text")
                    .h(px(120.0))
                    .child(Textarea::new(&text_input).h_full()),
            )
            .child(action_button(
                "inspector-apply-note",
                text("diagram_studio.panels.inspector.apply_note"),
                move |_ev, _window, app| {
                    let next_text = text_watch.read(app).value().to_string();
                    apply_host.update(app, |this, cx| {
                        if let Some(mut updated) = this
                            .session
                            .read(cx)
                            .optimistic()
                            .notes
                            .get(&note_id)
                            .cloned()
                        {
                            updated.text = next_text;
                            this.update_note(updated, cx);
                        }
                    });
                },
            ))
            .child(self.render_color_swatches(
                "inspector-note-color",
                Some(note_color),
                false,
                move |color, app| {
                    if let Some(rgba) = color {
                        host.update(app, |this, cx| {
                            if let Some(mut updated) = this
                                .session
                                .read(cx)
                                .optimistic()
                                .notes
                                .get(&note_id)
                                .cloned()
                            {
                                updated.style.color = rgba;
                                this.update_note(updated, cx);
                            }
                        });
                    }
                },
                cx,
            ))
            .into_any_element()
    }

    fn render_custom_type(
        &mut self,
        type_id: TypeId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let (ct_name, ct_kind, ct_def) = {
            let session = self.session.read(cx);
            let Some(ct) = session.optimistic().custom_types.get(&type_id) else {
                return self.render_no_selection(cx);
            };
            (
                ct.name.clone(),
                ct.kind,
                ct.definition.clone().unwrap_or_default(),
            )
        };
        let (name_input, def_input) =
            self.ensure_type_editors(type_id, &ct_name, &ct_def, window, cx);
        let host = cx.entity();
        let kind_host = host.clone();
        let apply_host = host.clone();
        let delete_host = host;
        let def_watch = def_input.clone();

        self.panel_shell(cx)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(section_header(
                        "inspector-type-header",
                        &text("diagram_studio.panels.inspector.type_header"),
                        cx,
                    ))
                    .child(
                        Button::new("inspector-delete-type")
                            .icon(IconName::Delete)
                            .xsmall()
                            .ghost()
                            .on_click(move |_ev, _window, app| {
                                delete_host
                                    .update(app, |this, cx| this.delete_custom_type(type_id, cx));
                            })
                            .tooltip(text("diagram_studio.panels.inspector.delete_type")),
                    ),
            )
            .child(div().child(Input::new(&name_input).small()))
            .child(
                Button::new("inspector-type-kind")
                    .label(fmt(
                        "diagram_studio.panels.inspector.type_kind_label",
                        &[("kind", text(type_kind_key(ct_kind)).as_str())],
                    ))
                    .xsmall()
                    .ghost()
                    .on_click(move |_ev, _window, app| {
                        kind_host.update(app, |this, cx| {
                            if let Some(mut updated) = this
                                .session
                                .read(cx)
                                .optimistic()
                                .custom_types
                                .get(&type_id)
                                .cloned()
                            {
                                updated.kind = next_type_kind(updated.kind);
                                this.update_custom_type(updated, cx);
                            }
                        });
                    }),
            )
            .child(
                div()
                    .id("inspector-type-def")
                    .h(px(84.0))
                    .child(Textarea::new(&def_input).h_full()),
            )
            .child(action_button(
                "inspector-apply-type-def",
                text("diagram_studio.panels.inspector.apply_type_definition"),
                move |_ev, _window, app| {
                    let val = def_watch.read(app).value().trim().to_owned();
                    apply_host.update(app, |this, cx| {
                        if let Some(mut updated) = this
                            .session
                            .read(cx)
                            .optimistic()
                            .custom_types
                            .get(&type_id)
                            .cloned()
                        {
                            updated.definition = (!val.is_empty()).then_some(val);
                            this.update_custom_type(updated, cx);
                        }
                    });
                },
            ))
            .into_any_element()
    }

    fn render_color_swatches(
        &self,
        id_prefix: &'static str,
        current: Option<Rgba8>,
        allow_clear: bool,
        on_pick: impl Fn(Option<Rgba8>, &mut App) + Clone + 'static,
        cx: &Context<Self>,
    ) -> gpui::AnyElement {
        let mut row = div()
            .id(id_prefix)
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(cx.theme().muted_foreground)
                    .child(text("diagram_studio.panels.inspector.color_header")),
            );
        for (idx, preset) in COLOR_PRESETS.iter().copied().enumerate() {
            let picked = current == Some(preset);
            let cb = on_pick.clone();
            row = row.child(
                Button::new((id_prefix, idx))
                    .xsmall()
                    .ghost()
                    .selected(picked)
                    .child(
                        div()
                            .w(px(12.0))
                            .h(px(12.0))
                            .rounded(px(3.0))
                            .bg(rgba_to_hsla(preset)),
                    )
                    .on_click(move |_ev, _window, app| cb(Some(preset), app)),
            );
        }
        if allow_clear {
            let cb = on_pick;
            row = row.child(
                Button::new((id_prefix, 999usize))
                    .label(text("diagram_studio.panels.inspector.clear_color"))
                    .xsmall()
                    .outline()
                    .disabled(current.is_none())
                    .on_click(move |_ev, _window, app| cb(None, app)),
            );
        }
        row.into_any_element()
    }
}

fn section_header(id: &'static str, title: &str, cx: &Context<InspectorPanel>) -> gpui::AnyElement {
    div()
        .id(id)
        .text_size(px(11.0))
        .text_color(cx.theme().muted_foreground)
        .child(SharedString::from(title.to_owned()))
        .into_any_element()
}

fn action_button(
    id: &'static str,
    label: String,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> gpui::AnyElement {
    Button::new(id)
        .label(label)
        .xsmall()
        .outline()
        .on_click(on_click)
        .into_any_element()
}
