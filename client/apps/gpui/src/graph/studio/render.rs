//! Window layout: toolbar, Graph Explorer, canvas with its overlays,
//! Inspector and the bottom panel (Generated SQL, Parameters, Results,
//! Activity). All panels resize by their dividers and collapse.

use gpui::{
    AnyElement, ClickEvent, Context, DispatchPhase, FontWeight, Hsla, IntoElement, MouseButton,
    MouseMoveEvent, MouseUpEvent, ParentElement, Render, SharedString, Styled, Window, anchored,
    canvas, deferred, div, point, prelude::*, px,
};
use gpui_component::Disableable as _;
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::Input;
use gpui_component::menu::{DropdownMenu, PopupMenuItem};
use gpui_component::select::Select;
use gpui_component::tab::{Tab, TabBar};
use serde_json::Value;
use sqlly_intel::graph::studio::ir::Direction;
use sqlly_intel::graph::studio::scene::{ExpansionKind, SceneStatus};
use sqlly_intel::graph::studio::schema::{EdgeTypeKind, NodeSource, SchemaWarning, TypeId};

use super::backend::{ExportFormat, ExportScope};
use super::model::truncate_label;
use super::paint::{paint_studio, type_color};
use super::view::{
    BottomTab, CanvasDrag, CountState, DoubleClick, Inspected, LoadState, Panel, StudioView,
};
use crate::app::StatusLevel;
use crate::localization;
use crate::pane_divider::{CollapseDirection, PaneDivider};
use crate::theme::Theme;

fn small_text(text: impl Into<SharedString>, color: Hsla) -> gpui::Div {
    div()
        .text_size(px(Theme::font_size_ratio(0.85)))
        .text_color(color)
        .child(text.into())
}

fn section_title(text: String) -> gpui::Div {
    div()
        .pt(px(Theme::scaled(10.0)))
        .pb(px(Theme::scaled(4.0)))
        .text_size(px(Theme::font_size_ratio(0.8)))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(Theme::text_dim())
        .child(text)
}

fn chip(text: String, color: Hsla) -> gpui::Div {
    div()
        .px(px(5.0))
        .rounded(px(4.0))
        .border_1()
        .border_color(color.opacity(0.6))
        .text_size(px(Theme::font_size_ratio(0.72)))
        .text_color(color)
        .whitespace_nowrap()
        .child(text)
}

fn level_color(level: StatusLevel) -> Hsla {
    match level {
        StatusLevel::Error => Theme::error(),
        StatusLevel::Warning => Theme::warning(),
        StatusLevel::Success => Theme::success(),
        _ => Theme::text_dim(),
    }
}

fn status_text(status: SceneStatus) -> String {
    localization::text(match status {
        SceneStatus::Loading => "graph.studio.status.loading",
        SceneStatus::Done => "graph.studio.status.done",
        SceneStatus::Partial => "graph.studio.status.partial",
        SceneStatus::Cancelled => "graph.studio.status.cancelled",
        SceneStatus::Failed => "graph.studio.status.failed",
        SceneStatus::Disconnected => "graph.studio.status.disconnected",
    })
}

fn status_color(status: SceneStatus) -> Hsla {
    match status {
        SceneStatus::Loading => Theme::info(),
        SceneStatus::Done => Theme::success(),
        SceneStatus::Partial => Theme::warning(),
        SceneStatus::Cancelled | SceneStatus::Disconnected => Theme::text_dim(),
        SceneStatus::Failed => Theme::error(),
    }
}

fn value_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "NULL".to_string(),
        other => other.to_string(),
    }
}

fn tab_label(tab: BottomTab) -> String {
    localization::text(match tab {
        BottomTab::Sql => "graph.studio.bottom.tab_sql",
        BottomTab::Parameters => "graph.studio.bottom.tab_parameters",
        BottomTab::Results => "graph.studio.bottom.tab_results",
        BottomTab::Activity => "graph.studio.bottom.tab_activity",
    })
}

impl StudioView {
    fn render_toolbar(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let profile = &self.context.profile;
        let target_label = if self.database.is_empty() {
            profile.name.clone()
        } else {
            localization::format(
                "graph.studio.toolbar.target",
                &[
                    ("connection", profile.name.as_str()),
                    ("database", self.database.as_str()),
                ],
            )
        };
        let this = cx.entity();
        let search = div()
            .relative()
            .w(px(s(340.0)))
            .capture_key_down(cx.listener(Self::on_search_key))
            .child(Input::new(&self.search_input).small())
            .when(self.suggestions_open && !self.suggestions.is_empty(), |d| {
                let mut list = div()
                    .flex()
                    .flex_col()
                    .w(px(s(340.0)))
                    .py(px(4.0))
                    .bg(Theme::popover_bg())
                    .border_1()
                    .border_color(Theme::popup_border())
                    .rounded(px(6.0))
                    .shadow_md();
                for (ix, sug) in self.suggestions.iter().enumerate() {
                    let active = ix == self.suggestion_ix;
                    list = list.child(
                        div()
                            .id(("studio-suggestion", ix))
                            .flex()
                            .justify_between()
                            .gap(px(8.0))
                            .px(px(8.0))
                            .py(px(3.0))
                            .when(active, |d| d.bg(Theme::selection_fill()))
                            .hover(|d| d.bg(Theme::row_hover()))
                            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                this.suggestion_ix = ix;
                                this.accept_suggestion(window, cx);
                            }))
                            .child(div().text_color(Theme::text()).child(sug.label.clone()))
                            .child(small_text(sug.detail.clone(), Theme::text_dim())),
                    );
                }
                d.child(
                    deferred(
                        div()
                            .absolute()
                            .top(px(s(28.0)))
                            .left_0()
                            .occlude()
                            .child(list),
                    )
                    .with_priority(2),
                )
            });
        let query_this = this.clone();
        let view_this = this.clone();
        let export_this = this.clone();
        let (legend, labels, dim, table, dbl) = (
            self.show_legend,
            self.show_edge_labels,
            self.dim_unrelated,
            self.table_view,
            self.double_click,
        );
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(s(6.0)))
            .px(px(s(10.0)))
            .py(px(s(6.0)))
            .border_b_1()
            .border_color(Theme::border())
            .bg(Theme::panel_bg())
            .child(
                div()
                    .max_w(px(s(240.0)))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_color(Theme::text_dim())
                    .child(target_label),
            )
            .child(
                div()
                    .w(px(s(140.0)))
                    .child(Select::new(&self.mode_select).small()),
            )
            .child(search)
            .child(
                Button::new("studio-search")
                    .small()
                    .label(localization::text("graph.studio.toolbar.search"))
                    .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| this.run_search(cx))),
            )
            .child(
                Button::new("studio-query")
                    .small()
                    .ghost()
                    .label(localization::text("graph.studio.toolbar.query"))
                    .dropdown_menu(move |menu, _, _| {
                        let open = query_this.clone();
                        let copy = query_this.clone();
                        menu.item(
                            PopupMenuItem::new(localization::text(
                                "graph.studio.toolbar.query_open_tab",
                            ))
                            .on_click(move |_, _, app| {
                                open.update(app, |v, cx| {
                                    let sql = v.generated_sql();
                                    v.open_sql_in_tab(sql, cx);
                                });
                            }),
                        )
                        .item(
                            PopupMenuItem::new(localization::text(
                                "graph.studio.toolbar.query_copy",
                            ))
                            .on_click(move |_, _, app| {
                                copy.update(app, |v, cx| {
                                    let sql = v.generated_sql();
                                    v.copy_text(sql, cx);
                                });
                            }),
                        )
                    }),
            )
            .child(
                Button::new("studio-undo")
                    .small()
                    .ghost()
                    .label(localization::text("graph.studio.toolbar.undo"))
                    .disabled(!self.scene.can_undo())
                    .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| this.undo(cx))),
            )
            .child(
                Button::new("studio-redo")
                    .small()
                    .ghost()
                    .label(localization::text("graph.studio.toolbar.redo"))
                    .disabled(!self.scene.can_redo())
                    .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| this.redo(cx))),
            )
            .child(
                div()
                    .w(px(s(130.0)))
                    .child(Select::new(&self.layout_select).small()),
            )
            .child(
                Button::new("studio-fit")
                    .small()
                    .ghost()
                    .label(localization::text("graph.studio.toolbar.fit"))
                    .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                        this.fit_all();
                        cx.notify();
                    })),
            )
            .child(
                Button::new("studio-fit-selection")
                    .small()
                    .ghost()
                    .label(localization::text("graph.studio.toolbar.fit_selection"))
                    .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                        this.fit_selection();
                        cx.notify();
                    })),
            )
            .child(
                Button::new("studio-view")
                    .small()
                    .ghost()
                    .label(localization::text("graph.studio.toolbar.view"))
                    .dropdown_menu(move |menu, _, _| {
                        let t = view_this.clone();
                        let toggle = move |label: String,
                                           checked: bool,
                                           f: fn(&mut StudioView, &mut Context<StudioView>)| {
                            let t = t.clone();
                            PopupMenuItem::new(label).checked(checked).on_click(move |_, _, app| {
                                t.update(app, |v, cx| {
                                    f(v, cx);
                                    cx.notify();
                                });
                            })
                        };
                        menu.item(toggle(
                            localization::text("graph.studio.toolbar.view_legend"),
                            legend,
                            |v, _| v.show_legend = !v.show_legend,
                        ))
                        .item(toggle(
                            localization::text("graph.studio.toolbar.view_edge_labels"),
                            labels,
                            |v, _| v.show_edge_labels = !v.show_edge_labels,
                        ))
                        .item(toggle(
                            localization::text("graph.studio.toolbar.view_dim_unrelated"),
                            dim,
                            |v, _| v.dim_unrelated = !v.dim_unrelated,
                        ))
                        .item(toggle(
                            localization::text("graph.studio.toolbar.view_table"),
                            table,
                            |v, cx| {
                                v.table_view = !v.table_view;
                                if v.table_view {
                                    v.rebuild_scene_grid(cx);
                                }
                            },
                        ))
                        .separator()
                        .item(toggle(
                            localization::text("graph.studio.toolbar.view_double_click_expand"),
                            dbl == DoubleClick::Expand,
                            |v, _| v.double_click = DoubleClick::Expand,
                        ))
                        .item(toggle(
                            localization::text("graph.studio.toolbar.view_double_click_inspect"),
                            dbl == DoubleClick::Inspect,
                            |v, _| v.double_click = DoubleClick::Inspect,
                        ))
                    }),
            )
            .child(
                Button::new("studio-export")
                    .small()
                    .ghost()
                    .label(localization::text("graph.studio.toolbar.export"))
                    .dropdown_menu(move |menu, _, _| {
                        let t = export_this.clone();
                        let item =
                            move |label: String, format: ExportFormat, scope: ExportScope| {
                                let t = t.clone();
                                PopupMenuItem::new(label).on_click(move |_, _, app| {
                                    t.update(app, |v, cx| v.export(format, scope, cx));
                                })
                            };
                        menu.item(item(
                            localization::text("graph.studio.toolbar.export_svg"),
                            ExportFormat::Svg,
                            ExportScope::Visible,
                        ))
                        .item(item(
                            localization::text("graph.studio.toolbar.export_nodes_csv"),
                            ExportFormat::NodesCsv,
                            ExportScope::Visible,
                        ))
                        .item(item(
                            localization::text("graph.studio.toolbar.export_edges_csv"),
                            ExportFormat::EdgesCsv,
                            ExportScope::Visible,
                        ))
                        .item(item(
                            localization::text("graph.studio.toolbar.export_json"),
                            ExportFormat::Json,
                            ExportScope::Visible,
                        ))
                        .item(item(
                            localization::text("graph.studio.toolbar.export_graphml"),
                            ExportFormat::GraphMl,
                            ExportScope::Visible,
                        ))
                        .separator()
                        .item(item(
                            localization::text("graph.studio.toolbar.export_selection_json"),
                            ExportFormat::Json,
                            ExportScope::Selected,
                        ))
                        .item(item(
                            localization::text("graph.studio.toolbar.export_loaded_json"),
                            ExportFormat::Json,
                            ExportScope::Loaded,
                        ))
                    }),
            )
            .child(
                Button::new("studio-save")
                    .small()
                    .ghost()
                    .label(localization::text("graph.studio.toolbar.save"))
                    .disabled(self.scene.is_empty())
                    .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| this.save_project(cx))),
            )
            .child(
                Button::new("studio-open")
                    .small()
                    .ghost()
                    .label(localization::text("graph.studio.toolbar.open"))
                    .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| this.open_project(cx))),
            )
            .into_any_element()
    }

    fn type_warning_chips(&self, type_id: &TypeId) -> Vec<gpui::Div> {
        let mut chips = Vec::new();
        for w in &self.schema.warnings {
            let text = match w {
                SchemaWarning::NoStableKey { type_id: t } if t == type_id => {
                    localization::text("graph.studio.explorer.badge_no_key")
                }
                SchemaWarning::UntrustedForeignKey { type_id: t } if t == type_id => {
                    localization::text("graph.studio.explorer.badge_untrusted")
                }
                SchemaWarning::UnconstrainedEdge { type_id: t } if t == type_id => {
                    localization::text("graph.studio.explorer.badge_unconstrained")
                }
                _ => continue,
            };
            chips.push(chip(text, Theme::warning()));
        }
        if let Some(e) = self.schema.edge_type(type_id) {
            if let EdgeTypeKind::ForeignKey { trusted: false, .. } = e.kind
                && !chips.is_empty()
            {
                // Already flagged by a warning.
            } else if let EdgeTypeKind::ForeignKey { trusted: false, .. } = e.kind {
                chips.push(chip(
                    localization::text("graph.studio.explorer.badge_untrusted_fk"),
                    Theme::warning(),
                ));
            }
            if e.kind.is_native() && !e.endpoints_known() && chips.is_empty() {
                chips.push(chip(
                    localization::text("graph.studio.explorer.badge_endpoints_unknown"),
                    Theme::warning(),
                ));
            }
        }
        chips
    }

    fn render_explorer(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let mut col = div()
            .id("studio-explorer")
            .flex()
            .flex_col()
            .size_full()
            .px(px(s(10.0)))
            .pb(px(s(10.0)))
            .overflow_y_scroll()
            .bg(Theme::sidebar_bg());
        match &self.schema_state {
            LoadState::Loading => {
                return col
                    .child(section_title(localization::text(
                        "graph.studio.explorer.title",
                    )))
                    .child(small_text(
                        localization::text("graph.studio.explorer.loading"),
                        Theme::text_dim(),
                    ))
                    .into_any_element();
            }
            LoadState::Failed(e) => {
                return col
                    .child(section_title(localization::text(
                        "graph.studio.explorer.title_failed",
                    )))
                    .child(small_text(
                        localization::format("graph.studio.explorer.failed", &[("error", e)]),
                        Theme::error(),
                    ))
                    .child(
                        Button::new("studio-retry-schema")
                            .small()
                            .label(localization::text("graph.studio.explorer.retry"))
                            .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                                this.load_schema(cx);
                                cx.notify();
                            })),
                    )
                    .into_any_element();
            }
            LoadState::Ready => {}
        }
        if let Some(reason) = self.native_unavailable_reason() {
            col = col.child(
                div()
                    .pt(px(s(8.0)))
                    .child(small_text(reason, Theme::text_dim())),
            );
        }
        if self.schema.partial {
            col = col.child(div().pt(px(s(6.0))).child(chip(
                localization::text("graph.studio.explorer.badge_partial"),
                Theme::warning(),
            )));
        }
        col = col.child(section_title(localization::format(
            "graph.studio.explorer.node_types",
            &[("count", self.schema.node_types.len())],
        )));
        if self.schema.node_types.is_empty() {
            col = col.child(small_text(
                localization::text("graph.studio.explorer.no_node_types"),
                Theme::text_dim(),
            ));
        }
        for (ix, t) in self.schema.node_types.iter().enumerate() {
            if !self.perspective.allows_node(&t.id) {
                continue;
            }
            let visible = !self.hidden_types.contains(&t.id);
            let type_id = t.id.clone();
            let sample_id = t.id.clone();
            let count_id = t.id.clone();
            let count: AnyElement = match self.type_counts.get(&t.id) {
                Some(CountState::Done(n)) => {
                    small_text(n.to_string(), Theme::text_dim()).into_any_element()
                }
                Some(CountState::Loading) => small_text(
                    localization::text("graph.studio.explorer.counting"),
                    Theme::text_dim(),
                )
                .into_any_element(),
                Some(CountState::Failed(e)) => div()
                    .id(("studio-count-failed", ix))
                    .child(small_text(
                        localization::text("graph.studio.explorer.count_failed"),
                        Theme::error(),
                    ))
                    .tooltip({
                        let e = e.clone();
                        move |window, cx| {
                            gpui_component::tooltip::Tooltip::new(e.clone()).build(window, cx)
                        }
                    })
                    .into_any_element(),
                None => Button::new(("studio-count", ix))
                    .xsmall()
                    .ghost()
                    .label(localization::text("graph.studio.explorer.count"))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _w, cx| {
                        this.count_type(count_id.clone(), cx)
                    }))
                    .into_any_element(),
            };
            col = col.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .py(px(2.0))
                    .child(
                        Checkbox::new(("studio-type-visible", ix))
                            .checked(visible)
                            .on_click(cx.listener(move |this, checked: &bool, _w, cx| {
                                this.set_type_hidden(type_id.clone(), !*checked, cx)
                            })),
                    )
                    .child(
                        div()
                            .size(px(10.0))
                            .rounded_full()
                            .bg(type_color(&self.perspective, &t.id)),
                    )
                    .child(
                        div()
                            .id(("studio-type-sample", ix))
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .cursor_pointer()
                            .hover(|d| d.text_color(Theme::accent()))
                            .child(t.name.clone())
                            .on_click(cx.listener(move |this, _: &ClickEvent, _w, cx| {
                                this.sample_type(sample_id.clone(), cx)
                            })),
                    )
                    .children(self.type_warning_chips(&t.id))
                    .child(count),
            );
        }
        col = col.child(section_title(localization::format(
            "graph.studio.explorer.edge_types",
            &[("count", self.schema.edge_types.len())],
        )));
        if self.schema.edge_types.is_empty() {
            col = col.child(small_text(
                localization::text("graph.studio.explorer.no_edge_types"),
                Theme::text_dim(),
            ));
        }
        for (ix, e) in self.schema.edge_types.iter().enumerate() {
            if !self.perspective.allows_edge(&e.id) {
                continue;
            }
            let visible = !self.hidden_edge_types.contains(&e.id);
            let type_id = e.id.clone();
            let ends = if e.endpoints_known() {
                e.endpoints
                    .iter()
                    .map(|(a, b)| {
                        let name = |t: &TypeId| {
                            self.schema
                                .node_type(t)
                                .map(|n| n.name.clone())
                                .unwrap_or_else(|| t.to_string())
                        };
                        format!("{} → {}", name(a), name(b))
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            } else {
                localization::text("graph.studio.explorer.endpoints_unknown")
            };
            col = col.child(
                div()
                    .flex()
                    .flex_col()
                    .py(px(2.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                Checkbox::new(("studio-edge-visible", ix))
                                    .checked(visible)
                                    .on_click(cx.listener(move |this, checked: &bool, _w, cx| {
                                        this.set_edge_type_hidden(type_id.clone(), !*checked, cx)
                                    })),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .child(e.name.clone()),
                            )
                            .children(self.type_warning_chips(&e.id)),
                    )
                    .child(
                        div()
                            .pl(px(22.0))
                            .child(small_text(ends, Theme::text_dim())),
                    ),
            );
        }
        col.into_any_element()
    }

    fn render_canvas(&self, cx: &mut Context<Self>) -> AnyElement {
        let paint = self.build_paint();
        let entity = cx.entity();
        let paint_entity = entity.clone();
        let surface = div()
            .id("graph-studio-canvas")
            .absolute()
            .inset_0()
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_canvas_mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::on_canvas_right_down))
            .on_mouse_move(cx.listener(Self::on_canvas_hover))
            // Leaving the canvas sends no move inside it: drop the hover
            // tooltip here or it stays where the pointer left.
            .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                if !*hovered && this.hovered.take().is_some() {
                    cx.notify();
                }
            }))
            .on_scroll(cx.listener(Self::on_scroll))
            .on_pinch(cx.listener(Self::on_pinch))
            .child(
                canvas(
                    move |bounds, _window, cx| {
                        entity.read(cx).canvas_bounds.set(Some(bounds));
                        paint
                    },
                    move |bounds, paint, window, cx| {
                        // Window-level, so a drag released outside the
                        // canvas or the window still ends (G30).
                        let mv = paint_entity.clone();
                        window.on_mouse_event(move |e: &MouseMoveEvent, phase, _w, cx| {
                            if phase == DispatchPhase::Capture
                                && mv.read(cx).drag != CanvasDrag::None
                            {
                                mv.update(cx, |v, cx| v.on_drag_move(e, cx));
                            }
                        });
                        let up = paint_entity.clone();
                        window.on_mouse_event(move |e: &MouseUpEvent, phase, _w, cx| {
                            if phase == DispatchPhase::Capture
                                && e.button == MouseButton::Left
                                && up.read(cx).drag != CanvasDrag::None
                            {
                                up.update(cx, |v, cx| v.on_drag_up(e, cx));
                            }
                        });
                        paint_studio(&paint, bounds, window, cx);
                    },
                )
                .size_full(),
            );
        let mut root = div()
            .relative()
            .size_full()
            .overflow_hidden()
            .child(surface);
        root = root.child(self.render_canvas_status(cx));
        if self.scene.is_empty() && self.requests.is_empty() {
            let text = match &self.schema_state {
                LoadState::Loading => localization::text("graph.studio.canvas.empty_loading"),
                _ => localization::text("graph.studio.canvas.empty"),
            };
            root = root.child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .p(px(24.0))
                    .child(small_text(text, Theme::text_dim())),
            );
        }
        if self.show_legend && !self.scene.is_empty() {
            root = root.child(self.render_legend());
        }
        if let Some((what, at)) = &self.hovered {
            let text = match what {
                Inspected::Node(k) => self.scene.node(k).map(|n| {
                    let full = if n.caption.is_empty() {
                        n.id.display()
                    } else {
                        n.caption.clone()
                    };
                    let (_, cut) = truncate_label(&full, super::model::LABEL_MAX_CHARS);
                    let type_name = self
                        .schema
                        .node_type(&n.type_id)
                        .map(|t| t.name.clone())
                        .unwrap_or_else(|| n.type_id.to_string());
                    if cut {
                        format!("{full}\n{type_name}")
                    } else {
                        type_name
                    }
                }),
                Inspected::Edge(k) => self.scene.edge(k).map(|e| {
                    self.schema
                        .edge_type(&e.type_id)
                        .map(|t| t.short_label())
                        .unwrap_or_else(|| e.type_id.to_string())
                }),
            };
            if let Some(text) = text {
                root = root.child(
                    div()
                        .absolute()
                        .left(px(at.0 + 14.0))
                        .top(px(at.1 + 14.0))
                        .max_w(px(360.0))
                        .px(px(6.0))
                        .py(px(3.0))
                        .rounded(px(4.0))
                        .bg(Theme::popover_bg())
                        .border_1()
                        .border_color(Theme::popup_border())
                        .text_size(px(Theme::font_size_ratio(0.85)))
                        .whitespace_normal()
                        .child(text),
                );
            }
        }
        root.into_any_element()
    }

    /// The status chip over the canvas: loading (with Cancel), failed,
    /// cancelled, partial, disconnected, or the last notice.
    fn render_canvas_status(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut row = div()
            .absolute()
            .top(px(8.0))
            .left(px(8.0))
            .right(px(8.0))
            .flex()
            .flex_wrap()
            .gap(px(6.0))
            .items_center();
        if !self.requests.is_empty() {
            row = row.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .px(px(8.0))
                    .py(px(3.0))
                    .rounded(px(6.0))
                    .bg(Theme::popover_bg())
                    .border_1()
                    .border_color(Theme::info())
                    .child(small_text(
                        localization::format(
                            "graph.studio.canvas.loading",
                            &[("count", self.requests.len())],
                        ),
                        Theme::info(),
                    ))
                    .child(
                        Button::new("studio-cancel-all")
                            .xsmall()
                            .ghost()
                            .label(localization::text("graph.studio.canvas.cancel"))
                            .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                                this.cancel_all(cx);
                            })),
                    ),
            );
        } else if let Some((status, error, _)) = self.latest_status()
            && matches!(
                status,
                SceneStatus::Failed
                    | SceneStatus::Cancelled
                    | SceneStatus::Partial
                    | SceneStatus::Disconnected
            )
            && self.notice.is_none()
        {
            let text = match error {
                Some(e) => format!("{}: {}", status_text(status), e),
                None => status_text(status),
            };
            row = row.child(chip(text, status_color(status)).bg(Theme::popover_bg()));
        }
        if let Some((level, text)) = &self.notice {
            row = row.child(
                div()
                    .id("studio-notice")
                    .max_w(px(640.0))
                    .px(px(8.0))
                    .py(px(3.0))
                    .rounded(px(6.0))
                    .bg(Theme::popover_bg())
                    .border_1()
                    .border_color(level_color(*level).opacity(0.6))
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .text_color(level_color(*level))
                    .whitespace_normal()
                    .cursor_pointer()
                    .child(text.clone())
                    .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                        this.notice = None;
                        cx.notify();
                    })),
            );
        }
        row.into_any_element()
    }

    fn render_legend(&self) -> AnyElement {
        let mut counts: std::collections::BTreeMap<TypeId, usize> = Default::default();
        for n in self.scene.visible_nodes() {
            *counts.entry(n.type_id.clone()).or_default() += 1;
        }
        let mut col = div()
            .absolute()
            .bottom(px(8.0))
            .left(px(8.0))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .px(px(8.0))
            .py(px(6.0))
            .rounded(px(6.0))
            .bg(Theme::popover_bg().opacity(0.92))
            .border_1()
            .border_color(Theme::border())
            .text_size(px(Theme::font_size_ratio(0.8)));
        for (type_id, n) in counts.iter().take(12) {
            let name = self
                .schema
                .node_type(type_id)
                .map(|t| t.name.clone())
                .unwrap_or_else(|| type_id.to_string());
            col = col.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .size(px(9.0))
                            .rounded_full()
                            .bg(type_color(&self.perspective, type_id)),
                    )
                    .child(localization::format(
                        "graph.studio.canvas.legend_entry",
                        &[("type_name", name), ("count", n.to_string())],
                    )),
            );
        }
        col = col.child(small_text(
            localization::format(
                "graph.studio.canvas.legend_totals",
                &[
                    (
                        "nodes",
                        super::view::count_label("nodes", self.scene.node_count()),
                    ),
                    (
                        "edges",
                        super::view::count_label("edges", self.scene.edge_count()),
                    ),
                ],
            ),
            Theme::text_dim(),
        ));
        if self.scene.expansions().iter().any(|e| e.truncated) {
            col = col.child(small_text(
                localization::text("graph.studio.canvas.legend_incomplete"),
                Theme::warning(),
            ));
        }
        col.into_any_element()
    }

    fn render_table_view(&self) -> AnyElement {
        let body: AnyElement = match &self.scene_grid {
            Some(grid) => grid.clone().into_any_element(),
            None => small_text(
                localization::text("graph.studio.table.empty"),
                Theme::text_dim(),
            )
            .into_any_element(),
        };
        div().size_full().child(body).into_any_element()
    }

    fn render_inspector(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let mut col = div()
            .id("studio-inspector")
            .flex()
            .flex_col()
            .size_full()
            .px(px(s(10.0)))
            .pb(px(s(10.0)))
            .overflow_y_scroll()
            .bg(Theme::sidebar_bg())
            .child(section_title(localization::text(
                "graph.studio.inspector.title",
            )));
        if self.table_view {
            col = col.child(
                Button::new("studio-inspect-table-row")
                    .small()
                    .label(localization::text(
                        "graph.studio.inspector.inspect_table_row",
                    ))
                    .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                        if let Some(id) = this.scene_grid_selection(cx) {
                            this.select_only(Some(id.clone()));
                            this.inspect(Inspected::Node(id));
                            cx.notify();
                        }
                    })),
            );
        }
        match self.inspected.clone() {
            None => col
                .child(small_text(
                    localization::text("graph.studio.inspector.empty"),
                    Theme::text_dim(),
                ))
                .into_any_element(),
            Some(Inspected::Node(id)) => self.render_node_inspector(col, id, cx),
            Some(Inspected::Edge(id)) => self.render_edge_inspector(col, id, cx),
        }
    }

    fn render_node_inspector(
        &self,
        mut col: gpui::Stateful<gpui::Div>,
        id: String,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(node) = self.scene.node(&id) else {
            return col.into_any_element();
        };
        let node_type = self.schema.node_type(&node.type_id);
        let type_name = node_type
            .map(|t| t.name.clone())
            .unwrap_or_else(|| node.type_id.to_string());
        col = col
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(1.1)))
                    .font_weight(FontWeight::SEMIBOLD)
                    .whitespace_normal()
                    .child(if node.caption.is_empty() {
                        node.id.display()
                    } else {
                        node.caption.clone()
                    }),
            )
            .child(small_text(node.id.display(), Theme::text_dim()))
            .child(
                div()
                    .flex()
                    .gap(px(6.0))
                    .pt(px(4.0))
                    .child(chip(
                        type_name,
                        type_color(&self.perspective, &node.type_id),
                    ))
                    .when(node.pinned, |d| {
                        d.child(chip(
                            localization::text("graph.studio.inspector.pinned"),
                            Theme::text_dim(),
                        ))
                    })
                    .when(node.missing, |d| {
                        d.child(chip(
                            localization::text("graph.studio.inspector.missing"),
                            Theme::error(),
                        ))
                    }),
            );
        // Actions.
        let (a, b, c, d, e, f) = (
            id.clone(),
            id.clone(),
            id.clone(),
            id.clone(),
            id.clone(),
            id.clone(),
        );
        let identity = node.id.display();
        let pinned = node.pinned;
        col = col.child(
            div()
                .flex()
                .flex_wrap()
                .gap(px(4.0))
                .pt(px(8.0))
                .child(
                    Button::new("studio-insp-expand")
                        .xsmall()
                        .label(localization::text("graph.studio.inspector.expand"))
                        .on_click(cx.listener(move |this, _: &ClickEvent, _w, cx| {
                            this.expand(vec![a.clone()], Direction::Both, Vec::new(), cx)
                        })),
                )
                .child(
                    Button::new("studio-insp-pin")
                        .xsmall()
                        .ghost()
                        .label(if pinned {
                            localization::text("graph.studio.inspector.unpin")
                        } else {
                            localization::text("graph.studio.inspector.pin")
                        })
                        .on_click(cx.listener(move |this, _: &ClickEvent, _w, cx| {
                            this.set_pinned(vec![b.clone()], !pinned, cx)
                        })),
                )
                .child(
                    Button::new("studio-insp-hide")
                        .xsmall()
                        .ghost()
                        .label(localization::text("graph.studio.inspector.hide"))
                        .on_click(cx.listener(move |this, _: &ClickEvent, _w, cx| {
                            this.set_hidden(vec![c.clone()], true, cx)
                        })),
                )
                .child(
                    Button::new("studio-insp-remove")
                        .xsmall()
                        .ghost()
                        .label(localization::text("graph.studio.inspector.remove"))
                        .on_click(cx.listener(move |this, _: &ClickEvent, _w, cx| {
                            this.remove_nodes(vec![d.clone()], cx)
                        })),
                )
                .child(
                    Button::new("studio-insp-copy")
                        .xsmall()
                        .ghost()
                        .label(localization::text("graph.studio.inspector.copy_identity"))
                        .on_click(cx.listener(move |this, _: &ClickEvent, _w, cx| {
                            this.copy_text(identity.clone(), cx)
                        })),
                )
                .child(
                    Button::new("studio-insp-open-row")
                        .xsmall()
                        .ghost()
                        .label(localization::text("graph.studio.inspector.open_row"))
                        .on_click(cx.listener(move |this, _: &ClickEvent, _w, cx| {
                            this.open_row_in_tab(e.clone(), cx)
                        })),
                ),
        );
        // Properties: light values from the scene, full values once fetched.
        col = col.child(section_title(localization::text(
            "graph.studio.inspector.properties",
        )));
        let fetched = self.fetched.get(&id);
        let props = match fetched {
            Some(Ok(full)) => full.clone(),
            _ => node.properties.clone(),
        };
        let hidden = self.perspective.hidden_properties.get(&node.type_id);
        for (k, v) in props.iter() {
            if hidden.is_some_and(|h| h.iter().any(|x| x == k)) {
                continue;
            }
            col = col.child(
                div()
                    .flex()
                    .gap(px(6.0))
                    .py(px(1.0))
                    .child(
                        div()
                            .w(px(110.0))
                            .flex_shrink_0()
                            .overflow_hidden()
                            .text_color(Theme::text_dim())
                            .child(k.clone()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .whitespace_normal()
                            .child(truncate_label(&value_text(v), 400).0),
                    ),
            );
        }
        if props.is_empty() {
            col = col.child(small_text(
                localization::text("graph.studio.inspector.no_properties"),
                Theme::text_dim(),
            ));
        }
        let has_wide = node_type.is_some_and(|t| t.properties.iter().any(|p| p.wide));
        if self.aux_loading.contains(&id) {
            col = col.child(small_text(
                localization::text("graph.studio.inspector.loading"),
                Theme::info(),
            ));
        } else if let Some(Err(e)) = fetched {
            col = col.child(small_text(
                localization::format("graph.studio.inspector.fetch_failed", &[("error", e)]),
                Theme::error(),
            ));
        } else if has_wide && fetched.is_none() {
            col = col.child(
                Button::new("studio-insp-fetch")
                    .xsmall()
                    .ghost()
                    .label(localization::text("graph.studio.inspector.load_full"))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _w, cx| {
                        this.fetch_full(f.clone(), cx)
                    })),
            );
        }
        // Relationships grouped by type, with direction counts.
        col = col.child(section_title(localization::text(
            "graph.studio.inspector.relationships",
        )));
        let mut groups: std::collections::BTreeMap<TypeId, (usize, usize)> = Default::default();
        for e in self.scene.incident_edges(&id) {
            let g = groups.entry(e.type_id.clone()).or_default();
            if e.id.source().canonical() == id {
                g.0 += 1;
            }
            if e.id.target().canonical() == id {
                g.1 += 1;
            }
        }
        if groups.is_empty() {
            col = col.child(small_text(
                localization::text("graph.studio.inspector.no_relationships"),
                Theme::text_dim(),
            ));
        }
        for (type_id, (out, inn)) in &groups {
            let name = self
                .schema
                .edge_type(type_id)
                .map(|t| t.qualified_label())
                .unwrap_or_else(|| type_id.to_string());
            col = col.child(
                div()
                    .flex()
                    .justify_between()
                    .gap(px(6.0))
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .child(name),
                    )
                    .child(small_text(
                        localization::format(
                            "graph.studio.inspector.relationship_counts",
                            &[("outgoing", out), ("incoming", inn)],
                        ),
                        Theme::text_dim(),
                    )),
            );
        }
        if !node.omitted.is_empty() {
            col = col.child(small_text(
                localization::text("graph.studio.inspector.more_not_loaded"),
                Theme::warning(),
            ));
        }
        match self.neighbour_counts.get(&id) {
            Some(Ok(counts)) => {
                for (type_id, n) in counts {
                    let name = self
                        .schema
                        .edge_type(type_id)
                        .map(|t| t.qualified_label())
                        .unwrap_or_else(|| type_id.to_string());
                    col = col.child(small_text(
                        localization::format(
                            "graph.studio.inspector.database_count",
                            &[("type_name", name), ("count", n.to_string())],
                        ),
                        Theme::text_dim(),
                    ));
                }
            }
            Some(Err(e)) => {
                col = col.child(small_text(
                    localization::format("graph.studio.inspector.count_failed", &[("error", e)]),
                    Theme::error(),
                ));
            }
            None => {}
        }
        let count_id = id.clone();
        col = col.child(
            div().pt(px(4.0)).child(
                Button::new("studio-insp-count")
                    .xsmall()
                    .ghost()
                    .label(localization::text(
                        "graph.studio.inspector.count_in_database",
                    ))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _w, cx| {
                        this.count_neighbours(count_id.clone(), cx)
                    })),
            ),
        );
        // Source record.
        if let Some(t) = node_type {
            col = col.child(section_title(localization::text(
                "graph.studio.inspector.source",
            )));
            let source = match &t.source {
                NodeSource::Table { table } | NodeSource::SqlServerNode { table } => {
                    table.display()
                }
                NodeSource::PgqVertex { graph, label, .. } => {
                    format!("{} : {label}", graph.display())
                }
                NodeSource::CypherLabel { graph, label } => format!("{graph} : {label}"),
                NodeSource::Query { name, .. } => name.clone(),
            };
            col = col.child(div().whitespace_normal().child(source));
            let key: Vec<String> = t
                .key
                .iter()
                .zip(node.id.key.iter())
                .map(|(c, v)| format!("{c} = {}", v.display()))
                .collect();
            if !key.is_empty() {
                col = col.child(small_text(key.join(", "), Theme::text_dim()));
            }
        }
        col.into_any_element()
    }

    fn render_edge_inspector(
        &self,
        mut col: gpui::Stateful<gpui::Div>,
        id: String,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(edge) = self.scene.edge(&id) else {
            return col.into_any_element();
        };
        let name = self
            .schema
            .edge_type(&edge.type_id)
            .map(|t| t.name.clone())
            .unwrap_or_else(|| edge.type_id.to_string());
        let caption = |k: &str| {
            self.scene
                .node(k)
                .map(|n| {
                    if n.caption.is_empty() {
                        n.id.display()
                    } else {
                        n.caption.clone()
                    }
                })
                .unwrap_or_default()
        };
        let (src, dst) = (edge.id.source().canonical(), edge.id.target().canonical());
        col = col
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(1.1)))
                    .font_weight(FontWeight::SEMIBOLD)
                    .whitespace_normal()
                    .child(name),
            )
            .child(small_text(
                localization::format(
                    "graph.studio.inspector.edge_ends",
                    &[("source", caption(&src)), ("target", caption(&dst))],
                ),
                Theme::text_dim(),
            ));
        let (a, b) = (src.clone(), dst.clone());
        let (t, h) = (edge.type_id.clone(), id.clone());
        let identity = edge.id.canonical();
        col = col.child(
            div()
                .flex()
                .flex_wrap()
                .gap(px(4.0))
                .pt(px(8.0))
                .child(
                    Button::new("studio-edge-ends")
                        .xsmall()
                        .label(localization::text(
                            "graph.studio.inspector.select_endpoints",
                        ))
                        .on_click(cx.listener(move |this, _: &ClickEvent, _w, cx| {
                            this.scene.selection = [a.clone(), b.clone()].into_iter().collect();
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("studio-edge-isolate")
                        .xsmall()
                        .ghost()
                        .label(localization::text("graph.studio.inspector.isolate_type"))
                        .on_click(cx.listener(move |this, _: &ClickEvent, _w, cx| {
                            this.isolate_edge_type(t.clone(), cx)
                        })),
                )
                .child(
                    Button::new("studio-edge-hide")
                        .xsmall()
                        .ghost()
                        .label(localization::text("graph.studio.inspector.edge_hide"))
                        .on_click(cx.listener(move |this, _: &ClickEvent, _w, cx| {
                            this.set_hidden(vec![h.clone()], true, cx)
                        })),
                )
                .child(
                    Button::new("studio-edge-copy")
                        .xsmall()
                        .ghost()
                        .label(localization::text(
                            "graph.studio.inspector.edge_copy_identity",
                        ))
                        .on_click(cx.listener(move |this, _: &ClickEvent, _w, cx| {
                            this.copy_text(identity.clone(), cx)
                        })),
                ),
        );
        col = col.child(section_title(localization::text(
            "graph.studio.inspector.edge_properties",
        )));
        if edge.properties.is_empty() {
            col = col.child(small_text(
                localization::text("graph.studio.inspector.edge_no_properties"),
                Theme::text_dim(),
            ));
        }
        for (k, v) in &edge.properties {
            col = col.child(
                div()
                    .flex()
                    .gap(px(6.0))
                    .child(
                        div()
                            .w(px(110.0))
                            .flex_shrink_0()
                            .text_color(Theme::text_dim())
                            .child(k.clone()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .whitespace_normal()
                            .child(truncate_label(&value_text(v), 400).0),
                    ),
            );
        }
        col.into_any_element()
    }

    fn render_bottom(&self, cx: &mut Context<Self>) -> AnyElement {
        let selected = BottomTab::ALL
            .iter()
            .position(|t| *t == self.bottom_tab)
            .unwrap_or(0);
        let this = cx.entity();
        let tabs = TabBar::new("studio-bottom-tabs")
            .underline()
            .selected_index(selected)
            .on_click(move |index: &usize, _w, app| {
                let index = *index;
                this.update(app, |v, cx| {
                    if let Some(t) = BottomTab::ALL.get(index) {
                        v.bottom_tab = *t;
                        cx.notify();
                    }
                });
            })
            .children(BottomTab::ALL.map(|t| Tab::new().label(tab_label(t))));
        let body: AnyElement = match self.bottom_tab {
            BottomTab::Sql => self.render_sql_tab(cx),
            BottomTab::Parameters => match &self.params_grid {
                Some(g) if !self.compiled.iter().all(|q| q.params.is_empty()) => {
                    g.clone().into_any_element()
                }
                _ => small_text(
                    localization::text("graph.studio.bottom.no_parameters"),
                    Theme::text_dim(),
                )
                .into_any_element(),
            },
            BottomTab::Results => match &self.results_grid {
                Some(g) => g.clone().into_any_element(),
                None => small_text(
                    localization::text("graph.studio.bottom.no_results"),
                    Theme::text_dim(),
                )
                .into_any_element(),
            },
            BottomTab::Activity => self.render_activity(cx),
        };
        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(Theme::panel_bg())
            .child(tabs)
            .child(div().flex_1().min_h_0().p(px(6.0)).child(body))
            .into_any_element()
    }

    fn render_sql_tab(&self, cx: &mut Context<Self>) -> AnyElement {
        let actions = div()
            .flex()
            .gap(px(4.0))
            .child(
                Button::new("studio-sql-copy")
                    .xsmall()
                    .ghost()
                    .label(localization::text("graph.studio.bottom.copy_sql"))
                    .disabled(self.compiled.is_empty())
                    .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                        let sql = this.generated_sql();
                        this.copy_text(sql, cx);
                    })),
            )
            .child(
                Button::new("studio-sql-open")
                    .xsmall()
                    .ghost()
                    .label(localization::text("graph.studio.bottom.open_sql"))
                    .disabled(self.compiled.is_empty())
                    .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                        let sql = this.generated_sql();
                        this.open_sql_in_tab(sql, cx);
                    })),
            );
        let mut body = div()
            .id("studio-sql")
            .flex()
            .flex_col()
            .gap(px(4.0))
            .size_full()
            .overflow_y_scroll()
            .child(actions);
        if let Some(e) = &self.compile_error {
            body = body.child(small_text(
                localization::format("graph.studio.bottom.compile_error", &[("error", e)]),
                Theme::error(),
            ));
        } else if self.compiled.is_empty() {
            body = body.child(small_text(
                localization::text("graph.studio.bottom.no_sql"),
                Theme::text_dim(),
            ));
        }
        for q in &self.compiled {
            body = body.child(
                div()
                    .p(px(6.0))
                    .rounded(px(4.0))
                    .bg(Theme::bg())
                    .font_family(Theme::editor_font_family())
                    .text_size(px(Theme::font_size_ratio(0.9)))
                    .whitespace_normal()
                    .children(
                        q.sql
                            .lines()
                            .map(|l| div().min_h(px(12.0)).child(l.to_string())),
                    ),
            );
            for note in &q.notes {
                body = body.child(small_text(note.clone(), Theme::warning()));
            }
        }
        body.into_any_element()
    }

    fn render_activity(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut col = div()
            .id("studio-activity")
            .flex()
            .flex_col()
            .size_full()
            .overflow_y_scroll();
        if self.scene.expansions().is_empty() {
            return col
                .child(small_text(
                    localization::text("graph.studio.bottom.no_activity"),
                    Theme::text_dim(),
                ))
                .into_any_element();
        }
        for (ix, e) in self.scene.expansions().iter().enumerate().rev() {
            let id = e.id;
            let mut row = div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .py(px(2.0))
                .border_b_1()
                .border_color(Theme::border())
                .child(chip(status_text(e.status), status_color(e.status)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .child(e.description.clone()),
                );
            if e.truncated {
                let text = if e.dropped_nodes == 0 && e.dropped_edges == 0 {
                    localization::text("graph.studio.bottom.truncated_limit")
                } else {
                    localization::format(
                        "graph.studio.bottom.truncated",
                        &[
                            ("nodes", super::view::count_label("nodes", e.dropped_nodes)),
                            ("edges", super::view::count_label("edges", e.dropped_edges)),
                        ],
                    )
                };
                row = row.child(chip(text, Theme::warning()));
            }
            if let Some(d) = self.timings.get(&id) {
                row = row.child(small_text(
                    localization::format(
                        "graph.studio.bottom.elapsed",
                        &[("ms", d.as_millis().to_string())],
                    ),
                    Theme::text_dim(),
                ));
            }
            if let Some(err) = &e.error {
                row = row.child(
                    div()
                        .id(("studio-activity-error", ix))
                        .max_w(px(320.0))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_color(Theme::error())
                        .text_size(px(Theme::font_size_ratio(0.85)))
                        .child(err.clone()),
                );
            }
            if e.status == SceneStatus::Loading {
                row = row.child(
                    Button::new(("studio-activity-cancel", ix))
                        .xsmall()
                        .ghost()
                        .label(localization::text("graph.studio.bottom.cancel"))
                        .on_click(cx.listener(move |this, _: &ClickEvent, _w, cx| {
                            this.cancel_request(id, cx)
                        })),
                );
            } else if e.kind != ExpansionKind::Import {
                row = row.child(
                    Button::new(("studio-activity-collapse", ix))
                        .xsmall()
                        .ghost()
                        .label(localization::text("graph.studio.bottom.collapse"))
                        .on_click(
                            cx.listener(move |this, _: &ClickEvent, _w, cx| this.collapse(id, cx)),
                        ),
                );
            }
            if !e.sql.is_empty() {
                let sql = e.sql.join(";\n\n");
                row = row.child(
                    Button::new(("studio-activity-sql", ix))
                        .xsmall()
                        .ghost()
                        .label(localization::text("graph.studio.bottom.activity_open_sql"))
                        .on_click(cx.listener(move |this, _: &ClickEvent, _w, cx| {
                            this.open_sql_in_tab(sql.clone(), cx)
                        })),
                );
            }
            col = col.child(row);
        }
        col.into_any_element()
    }
}

impl gpui::Focusable for StudioView {
    fn focus_handle(&self, _: &gpui::App) -> gpui::FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for StudioView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.mode_select_stale)
            && let Some(ix) = super::view::StudioMode::ALL
                .iter()
                .position(|m| *m == self.mode)
        {
            self.mode_select.update(cx, |select, cx| {
                select.set_selected_index(Some(gpui_component::IndexPath::new(ix)), window, cx)
            });
        }
        let this = cx.entity();
        let center: AnyElement = if self.table_view {
            self.render_table_view()
        } else {
            self.render_canvas(cx)
        };
        let mut main = div().flex().flex_row().flex_1().min_h_0();
        if !self.left_collapsed {
            main = main.child(
                div()
                    .w(px(self.left_w))
                    .flex_shrink_0()
                    .h_full()
                    .child(self.render_explorer(cx)),
            );
        }
        main = main.child(
            PaneDivider::vertical("studio-left-divider", CollapseDirection::Left)
                .label(localization::text("graph.studio.explorer.divider_label"))
                .collapsed(self.left_collapsed)
                .on_toggle({
                    let this = this.clone();
                    move |collapsed, _w, app| {
                        this.update(app, |v, cx| {
                            v.left_collapsed = collapsed;
                            cx.notify();
                        })
                    }
                })
                .on_drag_start({
                    let this = this.clone();
                    move |at, _w, app| this.update(app, |v, _| v.start_panel_drag(Panel::Left, at))
                }),
        );
        main = main.child(div().flex_1().min_w_0().h_full().child(center));
        main = main.child(
            PaneDivider::vertical("studio-right-divider", CollapseDirection::Right)
                .label(localization::text("graph.studio.inspector.divider_label"))
                .collapsed(self.right_collapsed)
                .on_toggle({
                    let this = this.clone();
                    move |collapsed, _w, app| {
                        this.update(app, |v, cx| {
                            v.right_collapsed = collapsed;
                            cx.notify();
                        })
                    }
                })
                .on_drag_start({
                    let this = this.clone();
                    move |at, _w, app| this.update(app, |v, _| v.start_panel_drag(Panel::Right, at))
                }),
        );
        if !self.right_collapsed {
            main = main.child(
                div()
                    .w(px(self.right_w))
                    .flex_shrink_0()
                    .h_full()
                    .child(self.render_inspector(cx)),
            );
        }
        let mut root = div()
            .id("graph-studio")
            .key_context("GraphStudio")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_mouse_move(cx.listener(Self::on_root_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_root_mouse_up))
            .size_full()
            .flex()
            .flex_col()
            .bg(Theme::bg())
            .font(Theme::ui_font())
            .text_size(px(Theme::font_size()))
            .text_color(Theme::text())
            .child(crate::window_menu_bar::secondary_title_bar(
                super::window_title(&self.database).into(),
                window,
            ))
            .child(self.render_toolbar(cx))
            .child(main)
            .child(
                PaneDivider::horizontal("studio-bottom-divider", CollapseDirection::Down)
                    .label(localization::text("graph.studio.bottom.divider_label"))
                    .collapsed(self.bottom_collapsed)
                    .on_toggle({
                        let this = this.clone();
                        move |collapsed, _w, app| {
                            this.update(app, |v, cx| {
                                v.bottom_collapsed = collapsed;
                                cx.notify();
                            })
                        }
                    })
                    .on_drag_start({
                        let this = this.clone();
                        move |at, _w, app| {
                            this.update(app, |v, _| v.start_panel_drag(Panel::Bottom, at))
                        }
                    }),
            );
        if !self.bottom_collapsed {
            root = root.child(
                div()
                    .h(px(self.bottom_h))
                    .flex_shrink_0()
                    .child(self.render_bottom(cx)),
            );
        }
        if let Some((menu, position)) = self.menu.clone() {
            // The popup dismisses itself on an outside press (the view
            // listens for that); a mouse-down-out here would also fire on
            // its submenus, which render outside this wrapper, and close
            // the menu before their items get the click.
            root = root.child(
                deferred(
                    anchored()
                        .position(point(position.x, position.y))
                        .child(div().occlude().child(menu)),
                )
                .with_priority(3),
            );
        }
        root
    }
}
