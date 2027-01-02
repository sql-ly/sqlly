//! Vector search: the RediSearch indexes with a vector field and the vector
//! sets of a database, what each is made of, and the nearest entries to a
//! vector or to one already stored.

use gpui::prelude::*;
use gpui::{AnyElement, Context, Entity, Render, Subscription, Window, div, px};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::{Disableable as _, IndexPath, Selectable as _, Sizable as _};
use sqlly_core::{CellValue, ConnectionProfile};
use sqlly_datatable::SqllyDataTable;
use sqlly_services::redis_queues::vector::{
    self, By, Hit, Index, MAX_NEIGHBOURS, Target, VectorError, VectorSet,
};
use sqlly_services::redis_queues::{Cmd, script};
use sqlly_services::tool_read::{ReadError, ToolTable};

use super::super::WorkbenchContext;
use super::super::kit::{self, CancelOnDrop, Load};
use super::{column, heading, labels, note, port, row, warning};
use crate::localization::{count, format, text};
use crate::theme::Theme;

/// Vector sets offered from the key walk.
const MAX_SETS: usize = 200;

struct Found {
    /// `None`: this server has no search module.
    indexes: Option<Vec<Index>>,
}

enum Results {
    Hits(Vec<Hit>),
    Wrong(VectorError),
}

pub(super) struct VectorPanel {
    ctx: WorkbenchContext,
    profile: Option<ConnectionProfile>,
    found: Load<Found>,
    sets: Vec<Vec<u8>>,
    targets: Vec<Target>,
    picker: Entity<SelectState<Vec<String>>>,
    picker_dirty: bool,
    target: Option<usize>,
    /// What the server says about the chosen vector set.
    set_info: Load<VectorSet>,
    set_name: Entity<InputState>,
    /// The key typed there that holds no vector set.
    not_a_set: Option<String>,
    by_vector: bool,
    query: Entity<InputState>,
    vector: Entity<InputState>,
    neighbours: Entity<InputState>,
    filter: Entity<InputState>,
    results: Load<Results>,
    grid: Option<Entity<SqllyDataTable>>,
    index_work: Option<CancelOnDrop>,
    set_work: Option<CancelOnDrop>,
    search_work: Option<CancelOnDrop>,
    _subscriptions: Vec<Subscription>,
}

fn target_label(target: &Target) -> String {
    match target {
        Target::Index { index, field, .. } => format!("{index} · {}", field.attribute),
        Target::Set { key, .. } => String::from_utf8_lossy(key).into_owned(),
    }
}

impl VectorPanel {
    pub(super) fn new(ctx: WorkbenchContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let picker = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let input = |key: &'static str, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(crate::localization::input_placeholder(window, cx, key))
            })
        };
        let set_name = input("workbench.queues.vector_set_placeholder", window, cx);
        let query = input("workbench.queues.vector_key_placeholder", window, cx);
        let vector = input("workbench.queues.vector_placeholder", window, cx);
        let filter = input("workbench.queues.vector_filter_placeholder", window, cx);
        let neighbours = cx.new(|cx| InputState::new(window, cx).default_value("10"));
        let mut subscriptions = vec![
            cx.subscribe_in(
                &picker,
                window,
                |this: &mut Self, select, event: &SelectEvent<Vec<String>>, _, cx| {
                    let SelectEvent::Confirm(value) = event;
                    let picked = value
                        .as_ref()
                        .and_then(|_| select.read(cx).selected_index(cx))
                        .map(|ix| ix.row);
                    this.pick(picked, cx);
                },
            ),
            cx.subscribe_in(
                &set_name,
                window,
                |this: &mut Self, _, event: &InputEvent, _, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.add_set(cx);
                    }
                },
            ),
        ];
        for input in [&query, &vector, &neighbours, &filter] {
            subscriptions.push(cx.subscribe_in(
                input,
                window,
                |this: &mut Self, _, event: &InputEvent, _, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.search(cx);
                    }
                },
            ));
        }
        Self {
            ctx,
            profile: None,
            found: Load::Idle,
            sets: Vec::new(),
            targets: Vec::new(),
            picker,
            picker_dirty: false,
            target: None,
            set_info: Load::Idle,
            set_name,
            not_a_set: None,
            by_vector: false,
            query,
            vector,
            neighbours,
            filter,
            results: Load::Idle,
            grid: None,
            index_work: None,
            set_work: None,
            search_work: None,
            _subscriptions: subscriptions,
        }
    }

    pub(super) fn connect(&mut self, profile: ConnectionProfile, cx: &mut Context<Self>) {
        self.profile = Some(profile);
        self.sets.clear();
        self.not_a_set = None;
        self.load(cx);
    }

    /// Offer the vector sets the key walk met.
    pub(super) fn suggest_sets(&mut self, keys: &[Vec<u8>], cx: &mut Context<Self>) {
        for key in keys {
            if self.sets.len() < MAX_SETS && !self.sets.contains(key) {
                self.sets.push(key.clone());
            }
        }
        self.list_targets(cx);
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        let Some(profile) = self.profile.clone() else {
            return;
        };
        self.found = Load::Loading;
        self.targets.clear();
        self.pick(None, cx);
        let ctx = self.ctx.clone();
        self.index_work = Some(kit::run_signed(
            &self.ctx,
            [profile],
            cx,
            move |[profile], cancel| {
                let port = port(&ctx, &profile, cancel);
                async move { vector::indexes(&port).await }
            },
            |this: &mut Self, result, cx| {
                this.found = match result {
                    Ok(indexes) => Load::Ready(Found { indexes }),
                    Err(error) => Load::Error(error),
                };
                this.list_targets(cx);
            },
        ));
        cx.notify();
    }

    fn indexes(&self) -> &[Index] {
        self.found
            .ready()
            .and_then(|found| found.indexes.as_deref())
            .unwrap_or_default()
    }

    /// Rebuild the list of what can be searched, keeping the choice.
    fn list_targets(&mut self, cx: &mut Context<Self>) {
        let chosen = self.target.and_then(|at| self.targets.get(at).cloned());
        let mut targets: Vec<Target> = self
            .indexes()
            .iter()
            .flat_map(|index| {
                index.fields.iter().map(move |field| Target::Index {
                    index: index.name.clone(),
                    json: index.json,
                    field: field.clone(),
                })
            })
            .collect();
        targets.extend(self.sets.iter().map(|key| Target::Set {
            key: key.clone(),
            dimensions: None,
        }));
        self.targets = targets;
        self.target = chosen.and_then(|old| {
            self.targets
                .iter()
                .position(|new| target_label(new) == target_label(&old))
        });
        self.picker_dirty = true;
        cx.notify();
    }

    fn pick(&mut self, target: Option<usize>, cx: &mut Context<Self>) {
        self.target = target;
        self.picker_dirty = true;
        self.set_info = Load::Idle;
        self.set_work = None;
        self.results = Load::Idle;
        self.search_work = None;
        self.grid = None;
        cx.notify();
        let (Some(profile), Some(Target::Set { key, .. })) =
            (self.profile.clone(), self.current().cloned())
        else {
            return;
        };
        self.set_info = Load::Loading;
        let ctx = self.ctx.clone();
        self.set_work = Some(kit::run_signed(
            &self.ctx,
            [profile],
            cx,
            move |[profile], cancel| {
                let port = port(&ctx, &profile, cancel);
                async move { vector::vector_set(&port, &key).await }
            },
            |this: &mut Self, result, _| {
                this.set_info = match result {
                    Ok(Some(info)) => Load::Ready(info),
                    // Deleted since it was listed.
                    Ok(None) => Load::Idle,
                    Err(error) => Load::Error(error),
                };
            },
        ));
    }

    fn current(&self) -> Option<&Target> {
        self.targets.get(self.target?)
    }

    /// Check the typed key and offer it when it is a vector set.
    fn add_set(&mut self, cx: &mut Context<Self>) {
        let name = self.set_name.read(cx).value().trim().to_string();
        let Some(profile) = self.profile.clone().filter(|_| !name.is_empty()) else {
            return;
        };
        self.not_a_set = None;
        let ctx = self.ctx.clone();
        let key = name.clone().into_bytes();
        self.set_work = Some(kit::run_signed(
            &self.ctx,
            [profile],
            cx,
            move |[profile], cancel| {
                let port = port(&ctx, &profile, cancel);
                async move { vector::vector_set(&port, &key).await }
            },
            move |this: &mut Self, result, cx| match result {
                Ok(Some(info)) => {
                    if !this.sets.contains(&info.key) {
                        this.sets.push(info.key.clone());
                    }
                    this.list_targets(cx);
                    let at = this
                        .targets
                        .iter()
                        .position(|t| matches!(t, Target::Set { key, .. } if *key == info.key));
                    this.pick(at, cx);
                }
                Ok(None) => this.not_a_set = Some(name),
                Err(error) => this.set_info = Load::Error(error),
            },
        ));
        cx.notify();
    }

    /// What the form asks for, or what is wrong with it.
    fn request(&self, cx: &gpui::App) -> Result<(Target, By, usize, String), VectorError> {
        let mut target = self.current().cloned().ok_or(VectorError::NoVector)?;
        if let (Target::Set { dimensions, .. }, Some(info)) = (&mut target, self.set_info.ready()) {
            *dimensions = info.dimensions;
        }
        let by = if self.by_vector {
            By::Vector(vector::parse_vector(&self.vector.read(cx).value())?)
        } else {
            let key = self.query.read(cx).value().to_string();
            if key.is_empty() {
                return Err(VectorError::NoVector);
            }
            By::Stored(key.into_bytes())
        };
        let filter = self.filter.read(cx).value().trim().to_string();
        Ok((
            target,
            by,
            neighbours(&self.neighbours.read(cx).value()),
            filter,
        ))
    }

    fn search(&mut self, cx: &mut Context<Self>) {
        let Some(profile) = self.profile.clone().filter(|_| self.target.is_some()) else {
            return;
        };
        self.grid = None;
        let (target, by, wanted, filter) = match self.request(cx) {
            Ok(request) => request,
            Err(error) => {
                self.results = Load::Ready(Results::Wrong(error));
                cx.notify();
                return;
            }
        };
        self.results = Load::Loading;
        let ctx = self.ctx.clone();
        let is_set = matches!(target, Target::Set { .. });
        self.search_work = Some(kit::run_signed(
            &self.ctx,
            [profile],
            cx,
            move |[profile], cancel| {
                let port = port(&ctx, &profile, cancel);
                async move {
                    match vector::search(&port, &target, &by, wanted, &filter).await {
                        Ok(hits) => Ok(Results::Hits(hits)),
                        Err(VectorError::Read(error)) => Err(error),
                        Err(error) => Ok(Results::Wrong(error)),
                    }
                }
            },
            move |this: &mut Self, result, cx| {
                this.results = match result {
                    Ok(results) => {
                        if let Results::Hits(hits) = &results
                            && !hits.is_empty()
                        {
                            this.grid = kit::grid(&hit_table(hits, is_set), cx);
                        }
                        Load::Ready(results)
                    }
                    Err(error) => Load::Error(error),
                };
            },
        ));
        cx.notify();
    }

    /// Hand the search over as the command it is.
    fn open_script(&mut self, cx: &mut Context<Self>) {
        let Some(profile) = self.profile.clone().filter(|_| self.target.is_some()) else {
            return;
        };
        let (target, by, wanted, filter) = match self.request(cx) {
            Ok(request) => request,
            Err(error) => {
                self.results = Load::Ready(Results::Wrong(error));
                cx.notify();
                return;
            }
        };
        let title = target_label(&target);
        let ctx = self.ctx.clone();
        self.search_work = Some(kit::run_signed(
            &self.ctx,
            [profile.clone()],
            cx,
            move |[reader], cancel| {
                let port = port(&ctx, &reader, cancel);
                async move {
                    // Reads the stored vector, which the command carries.
                    let made: Result<Cmd, VectorError> =
                        vector::search_command(&port, &target, &by, wanted, &filter).await;
                    match made {
                        Err(VectorError::Read(error)) => Err(error),
                        other => Ok(other),
                    }
                }
            },
            move |this: &mut Self, result: Result<Result<Cmd, VectorError>, ReadError>, cx| {
                match result {
                    Ok(Ok(command)) => {
                        this.ctx.open_query(&profile, title, script(&[command]), cx);
                    }
                    Ok(Err(error)) => this.results = Load::Ready(Results::Wrong(error)),
                    Err(error) => this.results = Load::Error(error),
                }
            },
        ));
        cx.notify();
    }

    fn render_target(&self) -> AnyElement {
        let card = |label: String, value: String| kit::card(label, value, None, None);
        match self.current() {
            None => div().into_any_element(),
            Some(Target::Index { index, json, field }) => {
                let index = self.indexes().iter().find(|i| i.name == *index);
                let number = |n: Option<i64>| n.map_or_else(|| "?".to_string(), count);
                let s = Theme::scaled;
                let kind = if *json { "JSON" } else { "HASH" };
                div()
                    .flex()
                    .flex_col()
                    .gap(px(s(8.0)))
                    .child(
                        kit::card_row()
                            .child(card(
                                text("workbench.queues.vector_documents"),
                                number(index.and_then(|i| i.documents)),
                            ))
                            .child(card(
                                text("workbench.queues.vector_dimension_count"),
                                count(field.dimensions),
                            ))
                            .child(card(
                                text("workbench.queues.vector_metric"),
                                field.metric.clone(),
                            ))
                            .child(card(
                                text("workbench.queues.vector_algorithm"),
                                field.algorithm.clone(),
                            ))
                            .child(card(
                                text("workbench.queues.vector_type"),
                                field.data_type.clone(),
                            )),
                    )
                    .child(note(format(
                        "workbench.queues.vector_covers",
                        &[
                            ("kind", kind.to_string()),
                            (
                                "prefixes",
                                index.map(|i| i.prefixes.join(", ")).unwrap_or_default(),
                            ),
                            ("field", field.identifier.clone()),
                        ],
                    )))
                    .when(!field.tuning.is_empty(), |d| {
                        d.child(note(pairs(&field.tuning)))
                    })
                    .children(index.and_then(|i| i.failures).filter(|n| *n > 0).map(|n| {
                        warning(format(
                            "workbench.queues.vector_failures",
                            &[("count", count(n))],
                        ))
                    }))
                    .when(index.is_some_and(|i| i.indexing), |d| {
                        d.child(warning(text("workbench.queues.vector_indexing")))
                    })
                    .into_any_element()
            }
            Some(Target::Set { .. }) => match &self.set_info {
                Load::Idle => note(text("workbench.queues.vector_set_gone")).into_any_element(),
                Load::Loading => kit::loading(),
                Load::Error(error) => kit::error_block(error),
                Load::Ready(info) => note(pairs(&info.details)).into_any_element(),
            },
        }
    }

    fn render_form(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let mode = |id: &'static str, label: String, by_vector: bool, cx: &mut Context<Self>| {
            Button::new(id)
                .label(label)
                .small()
                .selected(self.by_vector == by_vector)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.by_vector = by_vector;
                    cx.notify();
                }))
        };
        let is_set = matches!(self.current(), Some(Target::Set { .. }));
        let busy = self.results.is_loading();
        div()
            .flex()
            .flex_col()
            .gap(px(s(8.0)))
            .child(
                row()
                    .child(mode(
                        "queues-by-key",
                        text("workbench.queues.vector_by_key"),
                        false,
                        cx,
                    ))
                    .child(mode(
                        "queues-by-vector",
                        text("workbench.queues.vector_by_vector"),
                        true,
                        cx,
                    )),
            )
            .child(
                Input::new(if self.by_vector {
                    &self.vector
                } else {
                    &self.query
                })
                .small(),
            )
            .child(
                row()
                    .child(text("workbench.queues.vector_neighbours"))
                    .child(
                        div()
                            .w(px(s(80.0)))
                            .child(Input::new(&self.neighbours).small()),
                    )
                    .child(text("workbench.queues.vector_filter"))
                    .child(
                        div()
                            .w(px(s(280.0)))
                            .child(Input::new(&self.filter).small()),
                    )
                    .child(
                        Button::new("queues-vector-search")
                            .label(text("workbench.queues.vector_search"))
                            .small()
                            .primary()
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.search(cx))),
                    )
                    .child(
                        Button::new("queues-vector-script")
                            .label(text("workbench.queues.open_script"))
                            .small()
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.open_script(cx))),
                    ),
            )
            .child(note(if is_set {
                text("workbench.queues.vector_filter_note_set")
            } else {
                text("workbench.queues.vector_filter_note_index")
            }))
            .into_any_element()
    }

    fn render_results(&self) -> AnyElement {
        let s = Theme::scaled;
        match &self.results {
            Load::Idle => div().into_any_element(),
            Load::Loading => kit::loading(),
            Load::Error(error) => kit::error_block(error),
            Load::Ready(Results::Wrong(error)) => match labels::vector_error(error) {
                Ok(message) => warning(message).into_any_element(),
                Err(error) => kit::error_block(error),
            },
            Load::Ready(Results::Hits(_)) => match &self.grid {
                Some(grid) => div()
                    .h(px(s(280.0)))
                    .flex_none()
                    .border_1()
                    .border_color(Theme::border())
                    .child(grid.clone())
                    .into_any_element(),
                None => note(text("workbench.queues.vector_no_hits")).into_any_element(),
            },
        }
    }
}

/// `M 16 · EF 200`.
fn pairs(pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(name, value)| format!("{name} {value}"))
        .collect::<Vec<_>>()
        .join(" · ")
}

/// The number asked for, held to what one search may return.
fn neighbours(source: &str) -> usize {
    source
        .trim()
        .parse::<usize>()
        .unwrap_or(10)
        .clamp(1, MAX_NEIGHBOURS)
}

fn hit_table(hits: &[Hit], is_set: bool) -> ToolTable {
    ToolTable {
        columns: vec![
            column(
                if is_set {
                    text("workbench.queues.vector_member")
                } else {
                    text("workbench.queues.vector_key")
                },
                "string",
            ),
            column(
                if is_set {
                    text("workbench.queues.vector_similarity")
                } else {
                    text("workbench.queues.vector_distance")
                },
                "double",
            ),
        ],
        rows: hits
            .iter()
            .map(|hit| {
                vec![
                    CellValue::String(String::from_utf8_lossy(&hit.name).into_owned()),
                    hit.score.map_or(CellValue::Null, CellValue::F64),
                ]
            })
            .collect(),
        truncated: false,
    }
}

impl Render for VectorPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.picker_dirty {
            self.picker_dirty = false;
            let labels: Vec<String> = self.targets.iter().map(target_label).collect();
            let at = self.target.map(IndexPath::new);
            self.picker.update(cx, |state, cx| {
                state.set_items(labels, window, cx);
                state.set_selected_index(at, window, cx);
            });
        }
        let s = Theme::scaled;
        let body = div().flex().flex_col().gap(px(s(10.0)));
        if self.profile.is_none() {
            return body.child(note(text("workbench.queues.pick_connection")));
        }
        let broken: Vec<_> = self
            .indexes()
            .iter()
            .filter_map(|index| Some((index.name.clone(), index.error.clone()?)))
            .map(|(name, error)| {
                warning(format(
                    "workbench.queues.vector_index_error",
                    &[("index", name), ("error", error)],
                ))
            })
            .collect();
        let status = match &self.found {
            Load::Loading => Some(kit::loading()),
            Load::Error(error) => Some(kit::error_block(error)),
            Load::Ready(Found { indexes: None }) => {
                Some(note(text("workbench.queues.vector_no_module")).into_any_element())
            }
            Load::Ready(_) if self.targets.is_empty() => {
                Some(note(text("workbench.queues.vector_no_targets")).into_any_element())
            }
            _ => None,
        };
        let form = self.target.is_some().then(|| self.render_form(cx));
        body.child(
            row()
                .child(heading(text("workbench.queues.vector_target")))
                .child(
                    div()
                        .w(px(s(320.0)))
                        .child(Select::new(&self.picker).small().w_full()),
                )
                .child(
                    Button::new("queues-vector-reload")
                        .label(text("workbench.queues.vector_reload"))
                        .small()
                        .disabled(self.found.is_loading())
                        .on_click(cx.listener(|this, _, _, cx| this.load(cx))),
                )
                .child(
                    div()
                        .w(px(s(200.0)))
                        .child(Input::new(&self.set_name).small()),
                )
                .child(
                    Button::new("queues-vector-add")
                        .label(text("workbench.queues.vector_add_set"))
                        .small()
                        .on_click(cx.listener(|this, _, _, cx| this.add_set(cx))),
                ),
        )
        .children(status)
        .children(broken)
        .children(self.not_a_set.as_ref().map(|name| {
            warning(format(
                "workbench.queues.vector_not_a_set",
                &[("key", name)],
            ))
        }))
        .child(self.render_target())
        .children(form)
        .child(self.render_results())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_number_of_neighbours_stays_in_range() {
        assert_eq!(neighbours(" 25 "), 25);
        assert_eq!(neighbours("0"), 1);
        assert_eq!(neighbours("999999999"), MAX_NEIGHBOURS);
        assert_eq!(neighbours("ten"), 10);
    }

    #[test]
    fn a_missing_score_is_not_a_zero() {
        let table = hit_table(
            &[Hit {
                name: b"a".to_vec(),
                score: None,
            }],
            true,
        );
        assert_eq!(table.rows[0][1], CellValue::Null);
    }
}
