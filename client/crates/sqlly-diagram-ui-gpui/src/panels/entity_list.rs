//! The left panel: a searchable entity list grouped by schema plus collapsible
//! Areas, Notes and Custom Types sections (Spec §9's editor layout). Clicking
//! an entity selects it through the session's personal view (presence-staged);
//! double-clicking or clicking Locate focuses it on the canvas. Visibility
//! toggles mutate only `session.view_mut().filters` (never canonical state);
//! structural edits (duplicate, delete, collapse area, add/delete custom type)
//! stage commands through [`commands`].

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, InteractiveElement as _, IntoElement as _,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _, Window,
    div, px, relative, uniform_list,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::{ActiveTheme, IconName, Selectable as _, Sizable as _};

use super::{InspectorTarget, PanelEvent, commands, fmt, text};
use crate::panels::toolbar::Clock;
use sqlly_diagram_client::DiagramSession;
use sqlly_diagram_model::{
    AreaId, EntityId, LogicalPx, NoteId, Point as ModelPoint, SchemaId, TypeId,
};

/// A stable element id for a model id: the uuid's low 64 bits. Element ids
/// only need within-tree uniqueness; uuid collisions stay out of scope.
pub(crate) fn element_key(id: sqlly_diagram_model::EntityId) -> usize {
    id.as_uuid().as_u128() as usize
}

fn id_key<T: Into<uuid::Uuid> + Copy>(id: T) -> usize {
    let uuid: uuid::Uuid = id.into();
    uuid.as_u128() as usize
}

/// Height of every line of the table list; the list only builds what is on
/// screen and needs one height for that.
const ROW_HEIGHT: f32 = 26.0;

/// Default world offset for duplicating an entity from the list (32 logical px).
const DUPLICATE_OFFSET: ModelPoint = ModelPoint {
    x: LogicalPx(32 * 16),
    y: LogicalPx(32 * 16),
};

/// One row's data: the entity and its schema's display name.
#[derive(Clone, Debug, PartialEq)]
pub struct EntityRow {
    /// The entity's stable id.
    pub id: EntityId,
    /// The schema's display name.
    pub schema: String,
    /// The entity name.
    pub name: String,
}

type SchemaGroupRows = (
    SharedString,
    Option<SchemaId>,
    Vec<(EntityId, SharedString)>,
);

/// Cached grouped rows for a given `(optimistic_generation, query)` pair.
struct CachedGroups {
    generation: u64,
    query: String,
    no_entities: bool,
    groups: Arc<[SchemaGroupRows]>,
}

/// The left panel's searchable, schema-grouped entity list and object browser.
pub struct EntityListPanel {
    session: Entity<DiagramSession>,
    clock: Clock,
    search: Entity<InputState>,
    /// The entity currently renamed inline, and its input.
    renaming: Option<(EntityId, Entity<InputState>)>,
    /// True while the panel writes programmatic input values (the echo
    /// guard; see the repo's stateful-input rules).
    syncing: bool,
    /// The search string, mirrored from the input (the canonical value is
    /// the input state's).
    query: String,
    /// Cached grouped entity rows keyed by `(optimistic_generation, query)`.
    cached_groups: Option<CachedGroups>,
    /// Collapsible state for the secondary sections.
    areas_expanded: bool,
    notes_expanded: bool,
    types_expanded: bool,
}

impl EventEmitter<PanelEvent> for EntityListPanel {}

impl EntityListPanel {
    /// A panel over a session and the host clock. `window` is required
    /// because the search input is stateful.
    #[must_use]
    pub fn new(
        session: Entity<DiagramSession>,
        clock: Clock,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(text("diagram_studio.panels.entity_list.search_placeholder"))
        });
        let query_watch = search.clone();
        cx.subscribe_in(
            &search,
            window,
            move |this, _state, event: &InputEvent, _window, cx| {
                if let InputEvent::Change = event {
                    if this.syncing {
                        return;
                    }
                    this.query = query_watch.read(cx).value().to_string();
                    cx.notify();
                }
            },
        )
        .detach();
        Self {
            session,
            clock,
            search,
            renaming: None,
            syncing: false,
            query: String::new(),
            cached_groups: None,
            areas_expanded: true,
            notes_expanded: true,
            types_expanded: true,
        }
    }

    /// Programmatically updates the search query (used by tests and host shortcuts).
    pub fn set_query(&mut self, query: String, window: &mut Window, cx: &mut Context<Self>) {
        self.query = query.clone();
        self.syncing = true;
        self.search.update(cx, |state, cx| {
            state.set_value(query, window, cx);
        });
        self.syncing = false;
        cx.notify();
    }

    /// Drop the inline rename editor, if any (the studio calls this when the
    /// selection moves so a stale editor never lingers).
    pub fn cancel_rename(&mut self, cx: &mut Context<Self>) {
        if self.renaming.take().is_some() {
            cx.notify();
        }
    }

    /// The rows for the current query, grouped by schema in canonical order.
    /// The search matches the entity name, the qualified `schema.name` form,
    /// AND any column name on the entity, case-insensitively.
    #[must_use]
    pub fn grouped_rows(&self, cx: &App) -> Vec<(String, Vec<EntityRow>)> {
        let diagram = self.session.read(cx).optimistic();
        let query = self.query.as_str();
        let mut groups = BTreeMap::<&str, Vec<EntityRow>>::new();
        for entity in diagram.entities.values() {
            let schema_name = diagram
                .schemas
                .get(&entity.schema)
                .map_or("—", |schema| schema.name.as_str());
            if !query.is_empty() && !entity_matches_query(schema_name, entity, query) {
                continue;
            }
            groups.entry(schema_name).or_default().push(EntityRow {
                id: entity.id,
                schema: schema_name.to_owned(),
                name: entity.name.clone(),
            });
        }
        for rows in groups.values_mut() {
            rows.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
        }
        groups
            .into_iter()
            .map(|(schema, rows)| (schema.to_owned(), rows))
            .collect()
    }

    fn ensure_cached_groups(&mut self, cx: &App) -> &CachedGroups {
        let generation = self.session.read(cx).optimistic_generation();
        let valid = self
            .cached_groups
            .as_ref()
            .is_some_and(|c| c.generation == generation && c.query == self.query);
        if !valid {
            let session = self.session.read(cx);
            let diagram = session.optimistic();
            let no_entities = diagram.entities.is_empty();
            let query = self.query.as_str();
            let mut schema_ids: BTreeMap<&str, SchemaId> = BTreeMap::new();
            for s in diagram.schemas.values() {
                schema_ids.insert(s.name.as_str(), s.id);
            }
            let mut groups: BTreeMap<&str, Vec<(EntityId, SharedString)>> = BTreeMap::new();
            for entity in diagram.entities.values() {
                let schema_name = diagram
                    .schemas
                    .get(&entity.schema)
                    .map_or("—", |schema| schema.name.as_str());
                if !query.is_empty() && !entity_matches_query(schema_name, entity, query) {
                    continue;
                }
                groups
                    .entry(schema_name)
                    .or_default()
                    .push((entity.id, SharedString::from(entity.name.clone())));
            }
            let built: Vec<SchemaGroupRows> = groups
                .into_iter()
                .map(|(schema_name, mut rows)| {
                    rows.sort_by(|a, b| a.1.as_ref().cmp(b.1.as_ref()).then(a.0.cmp(&b.0)));
                    let sid = schema_ids.get(schema_name).copied();
                    (SharedString::from(schema_name.to_owned()), sid, rows)
                })
                .collect();
            self.cached_groups = Some(CachedGroups {
                generation,
                query: self.query.clone(),
                no_entities,
                groups: Arc::from(built),
            });
        }
        self.cached_groups
            .as_ref()
            .expect("cached_groups just populated")
    }

    /// Whether nothing survives the filter (the list's empty-state row).
    #[must_use]
    pub fn is_empty(&self, cx: &App) -> bool {
        self.grouped_rows(cx).is_empty()
    }

    /// The number of visible rows (the status bar's entity count reads the
    /// same view through the studio).
    #[must_use]
    pub fn visible_count(&self, cx: &App) -> usize {
        self.grouped_rows(cx)
            .iter()
            .map(|(_, rows)| rows.len())
            .sum()
    }

    fn select(&mut self, id: EntityId, cx: &mut Context<Self>) {
        let session = self.session.clone();
        session.update(cx, |session, _| session.stage_selection(vec![id]));
        cx.emit(PanelEvent::InspectTargetChanged(InspectorTarget::Entity(
            id,
        )));
        cx.emit(PanelEvent::SessionMutated);
    }

    fn focus_entity(&mut self, id: EntityId, cx: &mut Context<Self>) {
        let session = self.session.clone();
        session.update(cx, |session, _| session.stage_selection(vec![id]));
        cx.emit(PanelEvent::InspectTargetChanged(InspectorTarget::Entity(
            id,
        )));
        cx.emit(PanelEvent::FocusEntity(id));
        cx.emit(PanelEvent::SessionMutated);
    }

    /// Toggles relationship edge visibility in personal view filters (non-destructive).
    pub fn toggle_relationships_visibility(&mut self, cx: &mut Context<Self>) {
        self.session.update(cx, |session, _| {
            let filters = &mut session.view_mut().filters;
            filters.hide_relationships = !filters.hide_relationships;
        });
        cx.emit(PanelEvent::SessionMutated);
    }

    /// Toggles schema visibility in personal view filters (non-destructive).
    pub fn toggle_schema_visibility(&mut self, schema: SchemaId, cx: &mut Context<Self>) {
        self.session.update(cx, |session, _| {
            let list = &mut session.view_mut().filters.hidden_schemas;
            if let Some(pos) = list.iter().position(|id| *id == schema) {
                list.remove(pos);
            } else {
                list.push(schema);
            }
        });
        cx.emit(PanelEvent::SessionMutated);
    }

    /// Toggles entity visibility in personal view filters (non-destructive).
    pub fn toggle_entity_visibility(&mut self, entity: EntityId, cx: &mut Context<Self>) {
        self.session.update(cx, |session, _| {
            let list = &mut session.view_mut().filters.hidden_entities;
            if let Some(pos) = list.iter().position(|id| *id == entity) {
                list.remove(pos);
            } else {
                list.push(entity);
            }
        });
        cx.emit(PanelEvent::SessionMutated);
    }

    /// Toggles area visibility in personal view filters (non-destructive).
    pub fn toggle_area_visibility(&mut self, area: AreaId, cx: &mut Context<Self>) {
        self.session.update(cx, |session, _| {
            let list = &mut session.view_mut().filters.hidden_areas;
            if let Some(pos) = list.iter().position(|id| *id == area) {
                list.remove(pos);
            } else {
                list.push(area);
            }
        });
        cx.emit(PanelEvent::SessionMutated);
    }

    fn toggle_area_collapsed(&mut self, area_id: AreaId, cx: &mut Context<Self>) {
        let updated = self
            .session
            .read(cx)
            .optimistic()
            .areas
            .get(&area_id)
            .cloned()
            .map(|mut area| {
                area.collapsed = !area.collapsed;
                area
            });
        let Some(area) = updated else {
            return;
        };
        let now = (self.clock)();
        let session = self.session.clone();
        let result = session.update(cx, |session, _| {
            commands::stage_update_area(session, area, now)
        });
        self.report(result, cx);
    }

    fn duplicate_entity(&mut self, id: EntityId, cx: &mut Context<Self>) {
        let now = (self.clock)();
        let session = self.session.clone();
        let result = session.update(cx, |session, _| {
            commands::stage_duplicate_entities(session, &[id], DUPLICATE_OFFSET, now)
        });
        self.report(result, cx);
    }

    fn delete_entity(&mut self, id: EntityId, cx: &mut Context<Self>) {
        let now = (self.clock)();
        let session = self.session.clone();
        let result = session.update(cx, |session, _| {
            commands::stage_delete_entity(session, id, now)
        });
        self.report(result, cx);
    }

    fn delete_area(&mut self, id: AreaId, cx: &mut Context<Self>) {
        let now = (self.clock)();
        let session = self.session.clone();
        let result = session.update(cx, |session, _| {
            commands::stage_delete_area(session, id, now)
        });
        self.report(result, cx);
    }

    fn delete_note(&mut self, id: NoteId, cx: &mut Context<Self>) {
        let now = (self.clock)();
        let session = self.session.clone();
        let result = session.update(cx, |session, _| {
            commands::stage_delete_note(session, id, now)
        });
        self.report(result, cx);
    }

    fn add_custom_type(&mut self, cx: &mut Context<Self>) {
        let now = (self.clock)();
        let schema = commands::first_schema(self.session.read(cx));
        let session = self.session.clone();
        let result = session.update(cx, |session, _| {
            commands::stage_add_custom_type(session, schema, now)
        });
        if let Ok(submission) = &result
            && let Some(sqlly_diagram_client::engine_api::Operation::SetCustomType(
                sqlly_diagram_client::engine_api::TypeChange::Set(ct),
            )) = submission.operations.first()
        {
            cx.emit(PanelEvent::InspectTargetChanged(
                InspectorTarget::CustomType(ct.id),
            ));
        }
        self.report(result, cx);
    }

    fn delete_custom_type(&mut self, id: TypeId, cx: &mut Context<Self>) {
        let now = (self.clock)();
        let session = self.session.clone();
        let result = session.update(cx, |session, _| {
            commands::stage_delete_custom_type(session, id, now)
        });
        self.report(result, cx);
    }

    /// Surface a staging result to the studio (errors reach the status bar).
    fn report(
        &mut self,
        result: Result<commands::StagedSubmission, commands::StageError>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(submission) => cx.emit(PanelEvent::Staged(submission)),
            Err(error) => {
                let detail = error
                    .code()
                    .map(str::to_owned)
                    .unwrap_or_else(|| "stale-selection".to_owned());
                cx.emit(PanelEvent::ActionFailed(fmt(
                    "diagram_studio.panels.io.action_failed",
                    &[("error", detail.as_str())],
                )));
            }
        }
    }
}

/// Zero-alloc ASCII case-insensitive substring check with Unicode fallback.
fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.is_ascii() && haystack.is_ascii() {
        let n = needle.as_bytes();
        let h = haystack.as_bytes();
        if n.len() > h.len() {
            return false;
        }
        return h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n));
    }
    haystack.to_lowercase().contains(&needle.to_lowercase())
}

fn qualified_matches_query(schema: &str, name: &str, query: &str) -> bool {
    if contains_ignore_ascii_case(name, query) || contains_ignore_ascii_case(schema, query) {
        return true;
    }
    if let Some((left, right)) = query.split_once('.') {
        if left.len() <= schema.len()
            && right.len() <= name.len()
            && schema.is_ascii()
            && name.is_ascii()
            && query.is_ascii()
        {
            let s_tail = &schema.as_bytes()[schema.len() - left.len()..];
            let n_head = &name.as_bytes()[..right.len()];
            if s_tail.eq_ignore_ascii_case(left.as_bytes())
                && n_head.eq_ignore_ascii_case(right.as_bytes())
            {
                return true;
            }
        }
        return format!("{schema}.{name}")
            .to_lowercase()
            .contains(&query.to_lowercase());
    }
    false
}

fn entity_matches_query(
    schema_name: &str,
    entity: &sqlly_diagram_model::Entity,
    query: &str,
) -> bool {
    if qualified_matches_query(schema_name, &entity.name, query) {
        return true;
    }
    entity
        .column_data
        .values()
        .any(|col| contains_ignore_ascii_case(&col.name, query))
}

impl Render for EntityListPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl gpui::IntoElement {
        let cached = self.ensure_cached_groups(cx);
        let no_entities = cached.no_entities;
        let groups = Arc::clone(&cached.groups);

        let areas_expanded = self.areas_expanded;
        let notes_expanded = self.notes_expanded;
        let types_expanded = self.types_expanded;

        let (
            selected,
            hide_relationships,
            hidden_schemas,
            hidden_entities,
            hidden_areas,
            areas_count,
            areas_rows,
            notes_count,
            notes_rows,
            types_count,
            types_rows,
        ) = {
            let session = self.session.read(cx);
            let diagram = session.optimistic();
            let view = session.view();
            let filters = &view.filters;

            let selected: HashSet<EntityId> = view.selection.iter().copied().collect();
            let hidden_schemas: HashSet<SchemaId> =
                filters.hidden_schemas.iter().copied().collect();
            let hidden_entities: HashSet<EntityId> =
                filters.hidden_entities.iter().copied().collect();
            let hidden_areas: HashSet<AreaId> = filters.hidden_areas.iter().copied().collect();

            let areas_count = diagram.areas.len();
            let areas_rows: Vec<(AreaId, SharedString, bool)> = if areas_expanded {
                diagram
                    .areas
                    .values()
                    .map(|a| (a.id, SharedString::from(a.name.clone()), a.collapsed))
                    .collect()
            } else {
                Vec::new()
            };

            let notes_count = diagram.notes.len();
            let notes_rows: Vec<(NoteId, SharedString)> = if notes_expanded {
                diagram
                    .notes
                    .values()
                    .map(|note| {
                        let preview = note
                            .text
                            .lines()
                            .next()
                            .filter(|line| !line.trim().is_empty())
                            .unwrap_or("—");
                        (note.id, SharedString::from(preview.to_owned()))
                    })
                    .collect()
            } else {
                Vec::new()
            };

            let types_count = diagram.custom_types.len();
            let types_rows: Vec<(TypeId, SharedString)> = if types_expanded {
                diagram
                    .custom_types
                    .values()
                    .map(|ct| (ct.id, SharedString::from(ct.name.clone())))
                    .collect()
            } else {
                Vec::new()
            };

            (
                selected,
                filters.hide_relationships,
                hidden_schemas,
                hidden_entities,
                hidden_areas,
                areas_count,
                areas_rows,
                notes_count,
                notes_rows,
                types_count,
                types_rows,
            )
        };

        let mut body = div()
            .id("entity-list-body")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .px(px(8.0))
            .py(px(6.0));

        if no_entities {
            body = body.child(
                div()
                    .id("entity-list-empty")
                    .text_size(px(12.0))
                    .text_color(cx.theme().muted_foreground)
                    .child(text("diagram_studio.panels.entity_list.empty")),
            );
        } else if groups.is_empty() {
            body = body.child(
                div()
                    .id("entity-list-no-matches")
                    .text_size(px(12.0))
                    .text_color(cx.theme().muted_foreground)
                    .child(text("diagram_studio.panels.entity_list.no_matches")),
            );
        } else {
            // One line per schema and per table. Only the lines on screen are
            // built, so a diagram of a thousand tables scrolls like a small one.
            let lines: Vec<(usize, Option<usize>)> = groups
                .iter()
                .enumerate()
                .flat_map(|(group, (_, _, rows))| {
                    std::iter::once((group, None))
                        .chain((0..rows.len()).map(move |row| (group, Some(row))))
                })
                .collect();
            let count = lines.len();
            body = body.child(
                uniform_list(
                    "entity-list-rows",
                    count,
                    cx.processor(
                        move |this: &mut Self, range: std::ops::Range<usize>, window, cx| {
                            let mut out = Vec::with_capacity(range.len());
                            for (group_index, row) in range.filter_map(|at| lines.get(at)) {
                                let Some((schema, schema_id, rows)) = groups.get(*group_index)
                                else {
                                    continue;
                                };
                                match row.and_then(|row| rows.get(row)) {
                                    Some((id, name)) => out.push(this.render_row(
                                        *id,
                                        name.clone(),
                                        &selected,
                                        hidden_entities.contains(id),
                                        window,
                                        cx,
                                    )),
                                    None => out.push(this.render_schema_header(
                                        *group_index,
                                        schema.clone(),
                                        *schema_id,
                                        schema_id.is_some_and(|sid| hidden_schemas.contains(&sid)),
                                        cx,
                                    )),
                                }
                            }
                            out
                        },
                    ),
                )
                .w_full()
                .flex_1(),
            );
        }

        // Secondary collapsible sections: Areas, Notes, Types.
        // They keep a place of their own below the tables and scroll there.
        let sections = div()
            .id("entity-list-sections")
            .flex()
            .flex_col()
            .flex_shrink_0()
            .max_h(relative(0.5))
            .overflow_y_scroll()
            .px(px(8.0))
            .pb(px(6.0))
            .child(self.render_areas_section(areas_count, &areas_rows, &hidden_areas, cx))
            .child(self.render_notes_section(notes_count, &notes_rows, cx))
            .child(self.render_types_section(types_count, &types_rows, cx));

        let rel_host = cx.entity();
        div()
            .id("entity-list-panel")
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .bg(cx.theme().background)
            .child(
                div()
                    .id("entity-list-header")
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .px(px(8.0))
                    .py(px(6.0))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(cx.theme().muted_foreground)
                            .child(text("diagram_studio.panels.entity_list.title")),
                    )
                    .child(
                        Button::new("entity-list-toggle-relationships")
                            .icon(IconName::Network)
                            .xsmall()
                            .ghost()
                            .selected(hide_relationships)
                            .on_click(move |_ev, _window, app| {
                                rel_host.update(app, |this, cx| {
                                    this.toggle_relationships_visibility(cx);
                                });
                            })
                            .tooltip(text(
                                "diagram_studio.panels.entity_list.toggle_relationships_tooltip",
                            )),
                    ),
            )
            .child(
                div()
                    .id("entity-list-search")
                    .px(px(8.0))
                    .pb(px(6.0))
                    .child(Input::new(&self.search).small()),
            )
            .child(body)
            .child(sections)
            .into_any_element()
    }
}

impl EntityListPanel {
    fn render_schema_header(
        &self,
        group_index: usize,
        schema: SharedString,
        schema_id: Option<SchemaId>,
        hidden: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let host = cx.entity();
        let muted = cx.theme().muted_foreground;
        div()
            .id(("entity-list-group", group_index))
            .h(px(ROW_HEIGHT))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(
                div()
                    .truncate()
                    .text_size(px(11.0))
                    .text_color(if hidden { muted.opacity(0.45) } else { muted })
                    .child(schema),
            )
            .when_some(schema_id, |header, sid| {
                header.child(
                    Button::new(("entity-list-schema-vis", id_key(sid)))
                        .icon(if hidden {
                            IconName::EyeOff
                        } else {
                            IconName::Eye
                        })
                        .xsmall()
                        .ghost()
                        .on_click(move |_ev, _window, app| {
                            host.update(app, |this, cx| {
                                this.toggle_schema_visibility(sid, cx);
                            });
                        })
                        .tooltip(text(
                            "diagram_studio.panels.entity_list.toggle_schema_visibility_tooltip",
                        )),
                )
            })
            .into_any_element()
    }

    fn render_row(
        &self,
        id: EntityId,
        name: SharedString,
        selected: &HashSet<EntityId>,
        hidden: bool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let is_selected = selected.contains(&id);
        let is_renaming = self.renaming.as_ref().is_some_and(|(rid, _)| *rid == id);
        let mut row_div = div()
            .id(("entity-row", element_key(id)))
            .h(px(ROW_HEIGHT))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .px(px(6.0))
            .rounded(px(4.0))
            .when(is_selected, |row| row.bg(cx.theme().accent.opacity(0.15)))
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(move |this, _ev: &gpui::MouseDownEvent, _window, cx| {
                    this.select(id, cx);
                }),
            )
            .on_click(
                cx.listener(move |this, ev: &gpui::ClickEvent, _window, cx| {
                    if let gpui::ClickEvent::Mouse(click) = ev
                        && click.up.click_count >= 2
                    {
                        this.focus_entity(id, cx);
                    }
                }),
            );
        if is_renaming {
            if let Some((_rid, input)) = &self.renaming {
                row_div = row_div.child(Input::new(input).small());
            }
        } else {
            let vis_host = cx.entity();
            let locate_host = cx.entity();
            let dup_host = cx.entity();
            let delete_host = cx.entity();
            row_div = row_div
                .child(
                    div()
                        .id(("entity-row-name", element_key(id)))
                        .flex_1()
                        .truncate()
                        .text_size(px(12.0))
                        .when(hidden, |d| {
                            d.text_color(cx.theme().muted_foreground.opacity(0.5))
                        })
                        .child(name),
                )
                .child(
                    Button::new(("entity-row-vis", element_key(id)))
                        .icon(if hidden {
                            IconName::EyeOff
                        } else {
                            IconName::Eye
                        })
                        .xsmall()
                        .ghost()
                        .on_click(move |_ev, _window, app| {
                            vis_host.update(app, |this, cx| this.toggle_entity_visibility(id, cx));
                        })
                        .tooltip(text(
                            "diagram_studio.panels.entity_list.toggle_entity_visibility_tooltip",
                        )),
                )
                .child(
                    Button::new(("entity-row-locate", element_key(id)))
                        .icon(IconName::Search)
                        .xsmall()
                        .ghost()
                        .on_click(move |_ev, _window, app| {
                            locate_host.update(app, |this, cx| this.focus_entity(id, cx));
                        })
                        .tooltip(text("diagram_studio.panels.entity_list.locate_tooltip")),
                )
                .child(
                    Button::new(("entity-row-dup", element_key(id)))
                        .icon(IconName::Copy)
                        .xsmall()
                        .ghost()
                        .on_click(move |_ev, _window, app| {
                            dup_host.update(app, |this, cx| this.duplicate_entity(id, cx));
                        })
                        .tooltip(text("diagram_studio.panels.entity_list.duplicate_tooltip")),
                )
                .child(
                    Button::new(("entity-row-delete", element_key(id)))
                        .icon(IconName::Close)
                        .xsmall()
                        .ghost()
                        .on_click(move |_ev, _window, app| {
                            delete_host.update(app, |this, cx| this.delete_entity(id, cx));
                        })
                        .tooltip(text("diagram_studio.panels.entity_list.delete_tooltip")),
                );
        }
        row_div.into_any_element()
    }

    fn render_areas_section(
        &self,
        areas_count: usize,
        areas: &[(AreaId, SharedString, bool)],
        hidden_areas: &HashSet<AreaId>,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let host = cx.entity();
        let toggle_host = host.clone();
        let add_host = host.clone();
        let mut section = div()
            .id("entity-list-areas-section")
            .flex()
            .flex_col()
            .mt(px(8.0))
            .pt(px(6.0))
            .border_t_1()
            .border_color(cx.theme().border)
            .gap(px(2.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        Button::new("entity-list-areas-toggle")
                            .icon(if self.areas_expanded {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            })
                            .label(fmt(
                                "diagram_studio.panels.entity_list.areas_header",
                                &[("count", &areas_count.to_string())],
                            ))
                            .xsmall()
                            .ghost()
                            .on_click(move |_ev, _window, app| {
                                toggle_host.update(app, |this, cx| {
                                    this.areas_expanded = !this.areas_expanded;
                                    cx.notify();
                                });
                            }),
                    )
                    .child(
                        Button::new("entity-list-add-area")
                            .icon(IconName::Plus)
                            .xsmall()
                            .ghost()
                            .on_click(move |_ev, _window, app| {
                                add_host.update(app, |_this, cx| {
                                    cx.emit(PanelEvent::AddAreaRequested);
                                });
                            })
                            .tooltip(text("diagram_studio.panels.entity_list.add_area_tooltip")),
                    ),
            );
        if self.areas_expanded {
            for (area_id, area_name, collapsed) in areas {
                let area_id = *area_id;
                let collapsed = *collapsed;
                let hidden = hidden_areas.contains(&area_id);
                let inspect_host = host.clone();
                let vis_host = host.clone();
                let collapse_host = host.clone();
                let del_host = host.clone();
                section = section.child(
                    div()
                        .id(("area-row", id_key(area_id)))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .px(px(6.0))
                        .py(px(2.0))
                        .rounded(px(4.0))
                        .on_mouse_down(gpui::MouseButton::Left, move |_ev, _window, app| {
                            inspect_host.update(app, |_this, cx| {
                                cx.emit(PanelEvent::InspectTargetChanged(InspectorTarget::Area(
                                    area_id,
                                )));
                            });
                        })
                        .child(
                            div()
                                .flex_1()
                                .truncate()
                                .text_size(px(12.0))
                                .when(hidden, |d| {
                                    d.text_color(cx.theme().muted_foreground.opacity(0.5))
                                })
                                .child(area_name.clone()),
                        )
                        .child(
                            Button::new(("area-row-vis", id_key(area_id)))
                                .icon(if hidden {
                                    IconName::EyeOff
                                } else {
                                    IconName::Eye
                                })
                                .xsmall()
                                .ghost()
                                .on_click(move |_ev, _window, app| {
                                    vis_host.update(app, |this, cx| {
                                        this.toggle_area_visibility(area_id, cx);
                                    });
                                })
                                .tooltip(text(
                                    "diagram_studio.panels.entity_list.toggle_area_visibility_tooltip",
                                )),
                        )
                        .child(
                            Button::new(("area-row-collapse", id_key(area_id)))
                                .icon(if collapsed {
                                    IconName::ChevronRight
                                } else {
                                    IconName::ChevronDown
                                })
                                .xsmall()
                                .ghost()
                                .on_click(move |_ev, _window, app| {
                                    collapse_host.update(app, |this, cx| {
                                        this.toggle_area_collapsed(area_id, cx);
                                    });
                                })
                                .tooltip(text(
                                    "diagram_studio.panels.entity_list.toggle_area_collapse_tooltip",
                                )),
                        )
                        .child(
                            Button::new(("area-row-delete", id_key(area_id)))
                                .icon(IconName::Close)
                                .xsmall()
                                .ghost()
                                .on_click(move |_ev, _window, app| {
                                    del_host.update(app, |this, cx| this.delete_area(area_id, cx));
                                })
                                .tooltip(text(
                                    "diagram_studio.panels.entity_list.delete_area_tooltip",
                                )),
                        ),
                );
            }
        }
        section.into_any_element()
    }

    fn render_notes_section(
        &self,
        notes_count: usize,
        notes: &[(NoteId, SharedString)],
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let host = cx.entity();
        let toggle_host = host.clone();
        let add_host = host.clone();
        let mut section = div()
            .id("entity-list-notes-section")
            .flex()
            .flex_col()
            .mt(px(6.0))
            .pt(px(6.0))
            .border_t_1()
            .border_color(cx.theme().border)
            .gap(px(2.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        Button::new("entity-list-notes-toggle")
                            .icon(if self.notes_expanded {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            })
                            .label(fmt(
                                "diagram_studio.panels.entity_list.notes_header",
                                &[("count", &notes_count.to_string())],
                            ))
                            .xsmall()
                            .ghost()
                            .on_click(move |_ev, _window, app| {
                                toggle_host.update(app, |this, cx| {
                                    this.notes_expanded = !this.notes_expanded;
                                    cx.notify();
                                });
                            }),
                    )
                    .child(
                        Button::new("entity-list-add-note")
                            .icon(IconName::Plus)
                            .xsmall()
                            .ghost()
                            .on_click(move |_ev, _window, app| {
                                add_host.update(app, |_this, cx| {
                                    cx.emit(PanelEvent::AddNoteRequested);
                                });
                            })
                            .tooltip(text("diagram_studio.panels.entity_list.add_note_tooltip")),
                    ),
            );
        if self.notes_expanded {
            for (note_id, preview) in notes {
                let note_id = *note_id;
                let inspect_host = host.clone();
                let del_host = host.clone();
                section = section.child(
                    div()
                        .id(("note-row", id_key(note_id)))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .px(px(6.0))
                        .py(px(2.0))
                        .rounded(px(4.0))
                        .on_mouse_down(gpui::MouseButton::Left, move |_ev, _window, app| {
                            inspect_host.update(app, |_this, cx| {
                                cx.emit(PanelEvent::InspectTargetChanged(InspectorTarget::Note(
                                    note_id,
                                )));
                            });
                        })
                        .child(
                            div()
                                .flex_1()
                                .truncate()
                                .text_size(px(12.0))
                                .child(preview.clone()),
                        )
                        .child(
                            Button::new(("note-row-delete", id_key(note_id)))
                                .icon(IconName::Close)
                                .xsmall()
                                .ghost()
                                .on_click(move |_ev, _window, app| {
                                    del_host.update(app, |this, cx| this.delete_note(note_id, cx));
                                })
                                .tooltip(text(
                                    "diagram_studio.panels.entity_list.delete_note_tooltip",
                                )),
                        ),
                );
            }
        }
        section.into_any_element()
    }

    fn render_types_section(
        &self,
        types_count: usize,
        types: &[(TypeId, SharedString)],
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let host = cx.entity();
        let toggle_host = host.clone();
        let add_host = host.clone();
        let mut section = div()
            .id("entity-list-types-section")
            .flex()
            .flex_col()
            .mt(px(6.0))
            .pt(px(6.0))
            .border_t_1()
            .border_color(cx.theme().border)
            .gap(px(2.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        Button::new("entity-list-types-toggle")
                            .icon(if self.types_expanded {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            })
                            .label(fmt(
                                "diagram_studio.panels.entity_list.types_header",
                                &[("count", &types_count.to_string())],
                            ))
                            .xsmall()
                            .ghost()
                            .on_click(move |_ev, _window, app| {
                                toggle_host.update(app, |this, cx| {
                                    this.types_expanded = !this.types_expanded;
                                    cx.notify();
                                });
                            }),
                    )
                    .child(
                        Button::new("entity-list-add-type")
                            .icon(IconName::Plus)
                            .xsmall()
                            .ghost()
                            .on_click(move |_ev, _window, app| {
                                add_host.update(app, |this, cx| this.add_custom_type(cx));
                            })
                            .tooltip(text("diagram_studio.panels.entity_list.add_type_tooltip")),
                    ),
            );
        if self.types_expanded {
            for (type_id, type_name) in types {
                let type_id = *type_id;
                let inspect_host = host.clone();
                let del_host = host.clone();
                section = section.child(
                    div()
                        .id(("type-row", id_key(type_id)))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .px(px(6.0))
                        .py(px(2.0))
                        .rounded(px(4.0))
                        .on_mouse_down(gpui::MouseButton::Left, move |_ev, _window, app| {
                            inspect_host.update(app, |_this, cx| {
                                cx.emit(PanelEvent::InspectTargetChanged(
                                    InspectorTarget::CustomType(type_id),
                                ));
                            });
                        })
                        .child(
                            div()
                                .flex_1()
                                .truncate()
                                .text_size(px(12.0))
                                .child(type_name.clone()),
                        )
                        .child(
                            Button::new(("type-row-delete", id_key(type_id)))
                                .icon(IconName::Close)
                                .xsmall()
                                .ghost()
                                .on_click(move |_ev, _window, app| {
                                    del_host.update(app, |this, cx| {
                                        this.delete_custom_type(type_id, cx);
                                    });
                                })
                                .tooltip(text(
                                    "diagram_studio.panels.entity_list.delete_type_tooltip",
                                )),
                        ),
                );
            }
        }
        section.into_any_element()
    }
}
