//! The Definition section: an item's parts, prepared once into coloured
//! lines and drawn through a virtual list.

use super::*;

/// One line of a definition part, ready to draw.
struct PartLine {
    text: SharedString,
    highlights: Vec<(std::ops::Range<usize>, gpui::HighlightStyle)>,
}

/// A definition part prepared for display.
pub(super) struct PartView {
    /// `(generation, part_path, content_len, theme_key)`: another load,
    /// part, or theme rebuilds the highlighted lines.
    key: (u64, String, usize, u32),
    lines: Vec<PartLine>,
    /// Lines in the whole part, shown or not.
    total_lines: usize,
    /// The longest shown line, which sets the width lines scroll to.
    widest: usize,
    /// A line was cut at [`MAX_LINE_CHARS`], or the part at
    /// [`MAX_RENDERED_BYTES`] inside a line.
    shortened: bool,
}

impl PartView {
    fn build(key: (u64, String, usize, u32), kind: PartKind, text: &str) -> Self {
        let total_lines = text.lines().count();
        // Colour only what is shown.
        let mut end = text
            .match_indices('\n')
            .nth(MAX_RENDERED_LINES - 1)
            .map_or(text.len(), |(i, _)| i);
        let mut shortened = false;
        if end > MAX_RENDERED_BYTES {
            end = MAX_RENDERED_BYTES;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            // Cut inside a line, unless the cut happens to fall on a break.
            shortened = text.as_bytes().get(end) != Some(&b'\n');
        }
        let shown = &text[..end];
        let spans = definition_highlights(kind, shown);
        let mut lines = Vec::new();
        let mut line_start = 0usize;
        let (mut widest, mut widest_len) = (0usize, 0usize);
        for raw in shown.split('\n') {
            let line = raw.strip_suffix('\r').unwrap_or(raw);
            let mut highlights: Vec<(std::ops::Range<usize>, gpui::HighlightStyle)> =
                line_highlights(&spans, line_start, line)
                    .into_iter()
                    .map(|(r, color)| {
                        (
                            r,
                            gpui::HighlightStyle {
                                color: Some(color),
                                ..Default::default()
                            },
                        )
                    })
                    .collect();
            line_start += raw.len() + 1;
            let cut = (line.len() > MAX_LINE_CHARS)
                .then(|| line.char_indices().nth(MAX_LINE_CHARS).map(|(at, _)| at))
                .flatten();
            let text: SharedString = match cut {
                Some(at) => {
                    shortened = true;
                    highlights.retain_mut(|(r, _)| {
                        r.end = r.end.min(at);
                        r.start < r.end
                    });
                    format!("{}\u{2026}", &line[..at]).into()
                }
                None => line.to_string().into(),
            };
            if text.len() > widest_len {
                (widest, widest_len) = (lines.len(), text.len());
            }
            lines.push(PartLine { text, highlights });
        }
        Self {
            key,
            lines,
            total_lines,
            widest,
            shortened,
        }
    }
}

/// A numbered line of a definition part.
fn part_line_row(line: &PartLine, n: usize, wrap: bool, highlighted: bool) -> Div {
    div()
        .flex()
        .flex_row()
        .min_w_0()
        .when(highlighted, |d| d.bg(Theme::selection_fill()))
        .child(
            div()
                .w(s(44.0))
                .flex_none()
                .pr(s(10.0))
                .text_right()
                .text_color(Theme::text_dim())
                .child((n + 1).to_string()),
        )
        .child(
            div()
                .text_color(Theme::text())
                .map(|d| {
                    if wrap {
                        d.flex_1().min_w_0().whitespace_normal()
                    } else {
                        d.flex_none().whitespace_nowrap()
                    }
                })
                .child(
                    gpui::StyledText::new(line.text.clone())
                        .with_highlights(line.highlights.iter().cloned()),
                ),
        )
}

/// Most lines of one definition part shown. Only the lines in view are
/// laid out, so this bounds the prepared text, not the frame.
const MAX_RENDERED_LINES: usize = 20_000;

/// Most bytes of one definition part prepared for display (coloured and
/// split into lines). Copy always copies the whole part.
const MAX_RENDERED_BYTES: usize = 1024 * 1024;

/// Most characters of one line shown; a longer line (minified JSON) ends in
/// an ellipsis.
const MAX_LINE_CHARS: usize = 2000;

fn human_bytes(n: usize) -> String {
    const KB: f64 = 1024.0;
    let f = n as f64;
    if f < KB {
        format!("{n} B")
    } else if f < KB * KB {
        format!("{:.1} KB", f / KB)
    } else {
        format!("{:.1} MB", f / (KB * KB))
    }
}

fn part_kind_label(k: PartKind) -> String {
    t(match k {
        PartKind::Json => "fabric_studio.definition.kind_json",
        PartKind::Notebook => "fabric_studio.definition.kind_notebook",
        PartKind::Sql => "fabric_studio.definition.kind_sql",
        PartKind::Kql => "fabric_studio.definition.kind_kql",
        PartKind::Python => "fabric_studio.definition.kind_python",
        PartKind::Tmdl => "fabric_studio.definition.kind_tmdl",
        PartKind::PowerQuery => "fabric_studio.definition.kind_power_query",
        PartKind::Yaml => "fabric_studio.definition.kind_yaml",
        PartKind::Text => "fabric_studio.definition.kind_text",
        PartKind::Binary => "fabric_studio.definition.kind_binary",
    })
}

/// Syntax colour spans for a definition part, from the app's own read-only
/// highlighters: the JSON/YAML tokenizer the structured-data viewer uses and
/// the SQL tokenizer the editor and DDL view use (T-SQL, Fabric's SQL
/// dialect). Kinds without a tokenizer (Python, KQL, TMDL, Power Query,
/// text) stay plain. Sorted, non-overlapping and on char boundaries.
fn definition_highlights(kind: PartKind, text: &str) -> Vec<(std::ops::Range<usize>, Hsla)> {
    use crate::structured_data::{StructuredDataKind, classify};
    let raw: Vec<(std::ops::Range<usize>, Hsla)> = match kind {
        PartKind::Json | PartKind::Notebook | PartKind::Yaml => {
            let as_kind = if kind == PartKind::Yaml {
                StructuredDataKind::Yaml
            } else {
                StructuredDataKind::Json
            };
            classify(text, as_kind)
                .into_iter()
                .map(|s| {
                    (
                        s.start..s.end,
                        crate::structured_data_viewer::token_color(s.token),
                    )
                })
                .collect()
        }
        PartKind::Sql => {
            crate::sql_syntax::classify_for(sqlly_lang::sqlmodel::Dialect::SqlServer, text)
                .into_iter()
                .map(|t| (t.start..t.end, Theme::syntax_color(t.kind)))
                .collect()
        }
        _ => Vec::new(),
    };
    // The structured tokenizer returns spans in paint order (a key span is
    // laid over the string span under it), so later spans win per byte.
    // One slot per byte: kept to four bytes each, as the text can be large.
    const NONE: u32 = u32::MAX;
    let mut owner: Vec<u32> = vec![NONE; text.len()];
    for (ix, (range, _)) in raw.iter().enumerate() {
        let Ok(ix) = u32::try_from(ix) else { break };
        let end = range.end.min(text.len());
        for slot in owner.iter_mut().take(end).skip(range.start) {
            *slot = ix;
        }
    }
    let mut out: Vec<(std::ops::Range<usize>, Hsla)> = Vec::new();
    let mut start = 0usize;
    while start < owner.len() {
        let current = owner[start];
        let mut end = start + 1;
        while end < owner.len() && owner[end] == current {
            end += 1;
        }
        if current != NONE && text.is_char_boundary(start) && text.is_char_boundary(end) {
            out.push((start..end, raw[current as usize].1));
        }
        start = end;
    }
    out
}

/// The spans of [`definition_highlights`] that fall on one line starting at
/// byte `line_start` of the text, relative to that line and clipped to it.
fn line_highlights(
    spans: &[(std::ops::Range<usize>, Hsla)],
    line_start: usize,
    line: &str,
) -> Vec<(std::ops::Range<usize>, Hsla)> {
    let line_end = line_start + line.len();
    let first = spans.partition_point(|(r, _)| r.end <= line_start);
    spans[first..]
        .iter()
        .take_while(|(r, _)| r.start < line_end)
        .filter_map(|(r, color)| {
            let start = r.start.max(line_start) - line_start;
            let end = r.end.min(line_end) - line_start;
            (start < end && line.is_char_boundary(start) && line.is_char_boundary(end))
                .then_some((start..end, *color))
        })
        .collect()
}

fn part_problem_text(p: &PartProblem) -> String {
    match p {
        PartProblem::Path(PathProblem::Traversal) => {
            t("fabric_studio.definition.problem_traversal")
        }
        PartProblem::Path(PathProblem::Absolute) => t("fabric_studio.definition.problem_absolute"),
        PartProblem::Path(PathProblem::Empty) => t("fabric_studio.definition.problem_empty"),
        PartProblem::Path(PathProblem::InvalidCharacter(c)) => tf(
            "fabric_studio.definition.problem_invalid_char",
            &[("character", &format!("{c:?}"))],
        ),
        PartProblem::Path(PathProblem::ReservedName(n)) => tf(
            "fabric_studio.definition.problem_reserved_name",
            &[("name", n.as_str())],
        ),
        PartProblem::Path(PathProblem::TooLong) => t("fabric_studio.definition.problem_too_long"),
        PartProblem::BadBase64 => t("fabric_studio.definition.problem_bad_base64"),
        PartProblem::UnsupportedEncoding(e) => tf(
            "fabric_studio.definition.problem_encoding",
            &[("encoding", e.as_str())],
        ),
        PartProblem::TooLarge { bytes, limit } => tf(
            "fabric_studio.definition.problem_too_large",
            &[
                ("size", &human_bytes(*bytes)),
                ("limit", &human_bytes(*limit)),
            ],
        ),
        PartProblem::DuplicatePath => t("fabric_studio.definition.problem_duplicate"),
    }
}

impl FabricStudioView {
    pub(super) fn render_definition(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(item) = self.state.selected_item().cloned() else {
            return self.render_center_state(
                AppIcon::Inspect,
                t("fabric_studio.inspector.none_title"),
                t("fabric_studio.definition.pick_item_body"),
                None,
            );
        };
        let can_refresh = matches!(self.state.mode, Mode::Live { .. })
            && matches!(
                self.state.definitions.get(&item.key),
                Some(Load::Ready(_) | Load::Failed(_))
            );
        let refresh_key = item.key.clone();
        let header = self
            .section_header(Section::Definition, cx)
            .child(self.item_scope(&item))
            .when(can_refresh, |d| {
                d.child(div().flex_1()).child(
                    Button::new("fabric-def-refresh")
                        .small()
                        .outline()
                        .label(t("fabric_studio.definition.refresh"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.state.definitions.remove(&refresh_key);
                            this.load_definition_if_needed(cx);
                            cx.notify();
                        })),
                )
            });
        let body: AnyElement =
            match self.state.definitions.get(&item.key) {
                None => {
                    let supported = documented_support(&item.item_type, Operation::ReadDefinition);
                    if supported == Support::NotSupported {
                        self.render_failure(&Failure::NotSupported, RetryTarget::Nothing, cx)
                    } else if matches!(self.state.mode, Mode::Sample) {
                        self.render_sample_missing_definition(cx)
                    } else {
                        self.render_center_state(
                            AppIcon::Inspect,
                            t("fabric_studio.definition.not_loaded_title"),
                            t("fabric_studio.definition.not_loaded_body"),
                            Some(
                                Button::new("fabric-def-load")
                                    .label(t("fabric_studio.definition.load_button"))
                                    .disabled(!matches!(self.state.mode, Mode::Live { .. }))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.load_definition_if_needed(cx)
                                    })),
                            ),
                        )
                    }
                }
                Some(Load::Loading) | Some(Load::NotLoaded) => self.render_center_state(
                    AppIcon::Loading,
                    t("fabric_studio.definition.loading_title"),
                    t("fabric_studio.definition.loading_body"),
                    None,
                ),
                Some(Load::Failed(f)) => {
                    self.render_failure(f, RetryTarget::Definition(item.key.clone()), cx)
                }
                Some(Load::Ready(def)) => self.render_definition_parts(def, cx),
            };
        let search_bar = self.render_definition_search_bar(cx);
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(search_bar)
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }

    fn render_definition_search_bar(&self, cx: &mut Context<Self>) -> Div {
        let query = self.def_search_query.trim();
        let report = if !query.is_empty()
            && let Some(inv) = self.state.inventory.ready()
        {
            let defs: Vec<(ResourceKey, DecodedDefinition)> = self
                .state
                .definitions
                .iter()
                .filter_map(|(k, l)| l.ready().map(|d| (k.clone(), (**d).clone())))
                .collect();
            sqlly_fabric::search::search_definitions(
                inv,
                &defs,
                &sqlly_fabric::search::SearchQuery::literal(query),
            )
            .ok()
        } else {
            None
        };
        let md_export = report
            .as_ref()
            .map(sqlly_fabric::search::search_to_markdown);
        let mut bar = div()
            .px(s(16.0))
            .py(s(6.0))
            .border_b_1()
            .border_color(Theme::border())
            .flex()
            .flex_col()
            .gap(s(6.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(s(8.0))
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&self.def_search_input).small().cleanable(true)),
                    )
                    .when_some(md_export, |d, md| {
                        d.child(
                            Button::new("fabric-def-search-copy-md")
                                .small()
                                .outline()
                                .label(t("fabric_studio.definition.copy_search_md"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.copy(md.clone(), "fabric_studio.notices.copied", cx);
                                })),
                        )
                    }),
            );
        if let Some(rep) = report {
            let mut results = div()
                .id("fabric-def-search-results")
                .max_h(px(180.0))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(s(2.0));
            for (i, m) in rep.matches.iter().take(40).enumerate() {
                let target_key = m.item.clone();
                let target_part = m.part_path.clone();
                results = results.child(
                    div()
                        .id(("fabric-def-search-hit", i))
                        .px(s(8.0))
                        .py(s(3.0))
                        .rounded(px(4.0))
                        .cursor_pointer()
                        .hover(|st| st.bg(Theme::border().opacity(0.35)))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(s(8.0))
                        .text_size(px(Theme::font_size_ratio(0.84)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.state.select_item(target_key.clone());
                            this.state.selected_part = Some(target_part.clone());
                            cx.notify();
                        }))
                        .child(
                            div()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(Theme::text())
                                .child(format!("{} / {}", m.workspace_name, m.item_name)),
                        )
                        .child(
                            div()
                                .text_color(Theme::text_dim())
                                .child(format!("{}:{}", m.part_path, m.line_number)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .truncate()
                                .text_color(Theme::text_dim())
                                .child(m.line_preview.clone()),
                        ),
                );
            }
            bar = bar.child(results);
        }
        bar
    }

    /// The sample has no definition for the selected item: say so and list
    /// the sample items that do have one, each a row that selects it (Up,
    /// Down and Enter work too). Each row names its workspace, since the
    /// same item name can live in Dev and Prod.
    fn render_sample_missing_definition(&self, cx: &mut Context<Self>) -> AnyElement {
        let inv = self.state.inventory.ready();
        let mut rows = div().w_full().flex().flex_col().pt(s(10.0));
        for (ix, item) in self.state.items_with_definitions().into_iter().enumerate() {
            let key = item.key.clone();
            let cursor = self.state.sample_item_cursor.as_ref() == Some(&item.key);
            let ws = inv
                .and_then(|i| i.workspace(&item.key.workspace_id))
                .map(workspace_title)
                .unwrap_or_default();
            let dim = Theme::selection_fg(cursor, Theme::text_dim());
            rows = rows.child(
                div()
                    .id(("fabric-def-sample-item", ix))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(s(8.0))
                    .h(px(Theme::row_height()))
                    .px(s(10.0))
                    .rounded(s(4.0))
                    .border_1()
                    .border_color(focus_ring(cursor && self.list_focused))
                    .cursor_pointer()
                    .map(|d| selectable_row(d, cursor))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        window.focus(&this.focus_handle, cx);
                        this.pick_item(key.clone(), cx)
                    }))
                    .child(icon(item_icon(&item.item_type), dim))
                    .child(
                        div()
                            .flex_grow_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .text_color(Theme::text())
                            .child(item.display_name.clone()),
                    )
                    .child(
                        div()
                            .flex_shrink(1000.0)
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .text_color(dim)
                            .child(ws),
                    )
                    .child(
                        Icon::new(IconName::ChevronRight)
                            .size(px(Theme::inline_icon_size()))
                            .text_color(dim),
                    ),
            );
        }
        div()
            .id("fabric-def-sample-missing")
            .size_full()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .items_center()
            .p(s(24.0))
            .pt(s(48.0))
            .child(
                div()
                    .w_full()
                    .max_w(s(480.0))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(s(6.0))
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(Theme::text())
                            .child(t("fabric_studio.definition.sample_missing_title")),
                    )
                    .child(
                        div()
                            .w_full()
                            .whitespace_normal()
                            .text_center()
                            .text_color(Theme::text_dim())
                            .child(t("fabric_studio.definition.sample_missing_body")),
                    )
                    .child(
                        div()
                            .w_full()
                            .pt(s(14.0))
                            .pb(s(2.0))
                            .px(s(10.0))
                            .border_b_1()
                            .border_color(Theme::border())
                            .text_color(Theme::text_dim())
                            .child(t("fabric_studio.definition.sample_items_heading")),
                    )
                    .child(rows),
            )
            .into_any_element()
    }

    /// Width of Definition's parts column: a share of the section, kept
    /// between a readable minimum and the old fixed width, so the content
    /// header always has room for its path and Copy.
    fn definition_parts_width(&self) -> f32 {
        let section = self.content_width.get();
        let (lo, hi) = (Theme::scaled(180.0), Theme::scaled(300.0));
        if section <= 0.0 {
            hi
        } else {
            (section * 0.3).clamp(lo, hi)
        }
    }

    /// The part on show, prepared for display. Kept until another part (or
    /// another load of this definition) is shown.
    fn part_view(
        &self,
        _def: &DecodedDefinition,
        part: &sqlly_fabric::definition::DecodedPart,
        kind: PartKind,
        text: &str,
    ) -> Rc<PartView> {
        let theme_key = Theme::text().to_rgb().r.to_bits()
            ^ Theme::border().to_rgb().g.to_bits().rotate_left(7);
        let key = (self.generation, part.path.clone(), text.len(), theme_key);
        if let Some(view) = self.part_view.borrow().as_ref()
            && view.key == key
        {
            return view.clone();
        }
        let view = Rc::new(PartView::build(key, kind, text));
        self.part_lines.reset(view.lines.len());
        *self.part_view.borrow_mut() = Some(view.clone());
        view
    }

    /// The part's lines as a virtual list: only the lines in view are laid
    /// out. Long lines scroll sideways, or wrap with the toggle on.
    pub(super) fn jump_to_definition_line(
        &mut self,
        path: String,
        line: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        let target_idx = line.saturating_sub(1);
        self.state.selected_part = Some(path.clone());
        self.highlighted_part_line = Some((path, line.max(1)));
        self.part_lines.scroll_to_reveal_item(target_idx);
        self.part_scroll
            .scroll_to_item(target_idx, gpui::ScrollStrategy::Center);
        cx.notify();
    }

    fn render_part_lines(
        &self,
        view: Rc<PartView>,
        part_path: &str,
        wrap: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let highlighted_line = self
            .highlighted_part_line
            .as_ref()
            .filter(|(p, _)| p == part_path)
            .map(|(_, line)| line.saturating_sub(1));
        if wrap {
            // Wrapped lines differ in height.
            return gpui::list(
                self.part_lines.clone(),
                cx.processor(
                    move |_this, n: usize, _window, _cx| match view.lines.get(n) {
                        Some(line) => part_line_row(line, n, true, highlighted_line == Some(n))
                            .into_any_element(),
                        None => div().into_any_element(),
                    },
                ),
            )
            .size_full()
            .font_family(mono())
            .into_any_element();
        }
        let widest = view.widest;
        gpui::uniform_list(
            "fabric-def-content",
            view.lines.len(),
            cx.processor(move |_this, range: std::ops::Range<usize>, _window, _cx| {
                range
                    .filter_map(|n| {
                        view.lines
                            .get(n)
                            .map(|line| part_line_row(line, n, false, highlighted_line == Some(n)))
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.part_scroll)
        .with_horizontal_sizing_behavior(gpui::ListHorizontalSizingBehavior::Unconstrained)
        .with_width_from_item(Some(widest))
        .size_full()
        .font_family(mono())
        .into_any_element()
    }

    fn render_definition_parts(
        &self,
        def: &DecodedDefinition,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let current = self.state.current_part(def);
        let parts_w = self.definition_parts_width();
        let section_w = self.content_width.get();
        // The hash is the first thing to go when the content pane narrows;
        // the path then ellipsizes, and Copy never moves off the edge.
        let show_sha = section_w <= 0.0 || section_w - parts_w >= Theme::scaled(560.0);
        let mut parts = div()
            .id("fabric-def-parts")
            .w(px(parts_w))
            .flex_none()
            .overflow_y_scroll()
            .border_r_1()
            .border_color(Theme::border())
            .py(s(4.0))
            .child(
                div()
                    .px(s(12.0))
                    .py(s(6.0))
                    .min_w_0()
                    .whitespace_normal()
                    .text_color(Theme::text_dim())
                    .child({
                        let parts = def.parts.len().to_string();
                        let size = human_bytes(def.total_bytes());
                        match def.format.as_deref() {
                            Some(format) => tf(
                                "fabric_studio.definition.summary",
                                &[
                                    ("parts", parts.as_str()),
                                    ("size", size.as_str()),
                                    ("format", format),
                                ],
                            ),
                            None => tf(
                                "fabric_studio.definition.summary_no_format",
                                &[("parts", &parts), ("size", &size)],
                            ),
                        }
                    }),
            );
        for (ix, part) in def.parts.iter().enumerate() {
            let selected = current.is_some_and(|c| c.path == part.path);
            let path = part.path.clone();
            parts = parts.child(
                div()
                    .id(("fabric-def-part", ix))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(s(8.0))
                    .h(px(Theme::row_height()))
                    .mx(s(4.0))
                    .px(s(8.0))
                    .rounded(s(4.0))
                    .border_1()
                    .border_color(focus_ring(selected && self.list_focused))
                    .cursor_pointer()
                    .map(|d| selectable_row(d, selected))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        window.focus(&this.focus_handle, cx);
                        this.state.selected_part = Some(path.clone());
                        cx.notify();
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .font_family(mono())
                            .text_color(Theme::text())
                            .child(part.path.clone()),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_color(Theme::selection_fg(selected, Theme::text_dim()))
                            .font_family(mono())
                            .text_size(px(Theme::font_size_ratio(0.9)))
                            .child(human_bytes(part.bytes.len())),
                    ),
            );
        }
        if !def.rejected.is_empty() {
            parts = parts.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(s(6.0))
                    .px(s(12.0))
                    .pt(s(12.0))
                    .pb(s(4.0))
                    .child(icon(AppIcon::Lock, Theme::warning()))
                    .child(t("fabric_studio.definition.rejected_title")),
            );
            for r in &def.rejected {
                parts = parts.child(
                    div()
                        .px(s(12.0))
                        .py(s(2.0))
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .child(
                            div()
                                .font_family(mono())
                                .text_color(Theme::text())
                                .min_w_0()
                                .overflow_hidden()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .child(r.raw_path.clone()),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .text_color(Theme::text_dim())
                                .whitespace_normal()
                                .child(part_problem_text(&r.problem)),
                        ),
                );
            }
        }

        let content: AnyElement = match current {
            None => self.render_center_state(
                AppIcon::Inspect,
                t("fabric_studio.definition.no_parts_title"),
                t("fabric_studio.definition.no_parts_body"),
                None,
            ),
            Some(part) => match (&part.text, part.kind) {
                (Some(text), kind) if kind != PartKind::Binary => {
                    let wrap = self.state.definition_wrap;
                    // Line count, colours and the shortened text are worked
                    // out once per part, not on every frame.
                    let view = self.part_view(def, part, kind, text);
                    let total = view.total_lines;
                    let shown_lines = view.lines.len();
                    let shortened = view.shortened;
                    let content = self.render_part_lines(view, &part.path, wrap, cx);
                    div()
                        .size_full()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(s(8.0))
                                .min_w_0()
                                .px(s(12.0))
                                .py(s(6.0))
                                .border_b_1()
                                .border_color(Theme::border())
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(s(80.0))
                                        .font_family(mono())
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .whitespace_nowrap()
                                        .child(part.path.clone()),
                                )
                                .child(
                                    div()
                                        .flex_none()
                                        .text_color(Theme::text_dim())
                                        .child(part_kind_label(kind)),
                                )
                                .when(show_sha, |d| {
                                    d.child(
                                        div()
                                            .flex_none()
                                            .font_family(mono())
                                            .text_color(Theme::text_dim())
                                            .child(format!(
                                                "sha256 {}",
                                                &part.sha256[..12.min(part.sha256.len())]
                                            )),
                                    )
                                })
                                .child(
                                    Button::new("fabric-def-wrap")
                                        .small()
                                        .ghost()
                                        .selected(wrap)
                                        .label(t("fabric_studio.definition.wrap_lines"))
                                        .tooltip(t("fabric_studio.definition.wrap_lines_tooltip"))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.state.definition_wrap =
                                                !this.state.definition_wrap;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new("fabric-def-copy")
                                        .small()
                                        .ghost()
                                        .icon(Icon::empty().path(AppIcon::Copy.path()))
                                        .tooltip_with_action(
                                            t("fabric_studio.definition.copy_part"),
                                            &CopyCurrentPart,
                                            Some(KEY_CONTEXT),
                                        )
                                        // The full text, read when asked for:
                                        // nothing is copied per frame.
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let Some(text) = this.state.current_part_text() {
                                                this.copy(text, "fabric_studio.notices.copied", cx)
                                            }
                                        })),
                                ),
                        )
                        .when(shortened, |d| {
                            d.child(
                                div()
                                    .px(s(12.0))
                                    .py(s(4.0))
                                    .min_w_0()
                                    .whitespace_normal()
                                    .text_color(Theme::text_dim())
                                    .child(t("fabric_studio.definition.shortened")),
                            )
                        })
                        .when(total > shown_lines, |d| {
                            d.child(
                                div()
                                    .px(s(12.0))
                                    .py(s(4.0))
                                    .min_w_0()
                                    .whitespace_normal()
                                    .text_color(Theme::text_dim())
                                    .child(tf(
                                        "fabric_studio.definition.truncated",
                                        &[
                                            ("shown", &shown_lines.to_string()),
                                            ("total", &total.to_string()),
                                        ],
                                    )),
                            )
                        })
                        .child(div().flex_1().min_h_0().p(s(8.0)).child(content))
                        .into_any_element()
                }
                _ => self.render_center_state(
                    AppIcon::Inspect,
                    t("fabric_studio.definition.binary_title"),
                    tf(
                        "fabric_studio.definition.binary_body",
                        &[("size", &human_bytes(part.bytes.len()))],
                    ),
                    None,
                ),
            },
        };
        let item_name = self
            .state
            .selected
            .as_ref()
            .map(|k| self.item_name(k))
            .unwrap_or_default();
        let bpa_panel = self.render_tmdl_bpa_panel(def, cx);
        let dag_panel =
            self.render_pipeline_dag_panel(&item_name, def, "fabric-def-copy-mermaid", cx);
        div()
            .size_full()
            .flex()
            .flex_col()
            .when_some(bpa_panel, |d, panel| {
                d.child(
                    div()
                        .px(s(12.0))
                        .py(s(8.0))
                        .border_b_1()
                        .border_color(Theme::border())
                        .child(panel),
                )
            })
            .when_some(dag_panel, |d, panel| {
                d.child(
                    div()
                        .px(s(12.0))
                        .py(s(8.0))
                        .border_b_1()
                        .border_color(Theme::border())
                        .child(panel),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_row()
                    .child(parts)
                    .child(div().flex_1().min_w_0().child(content)),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_well_formed(text: &str, spans: &[(std::ops::Range<usize>, Hsla)]) {
        let mut last = 0;
        for (r, _) in spans {
            assert!(r.start >= last && r.start < r.end && r.end <= text.len());
            assert!(text.is_char_boundary(r.start) && text.is_char_boundary(r.end));
            last = r.end;
        }
    }

    #[test]
    fn definition_parts_are_coloured_by_the_app_tokenizers() {
        let json = "{\n  \"name\": \"GoldLoad\",\n  \"retries\": 3,\n  \"ok\": true\n}";
        let spans = definition_highlights(PartKind::Json, json);
        assert!(!spans.is_empty());
        assert_well_formed(json, &spans);
        assert!(
            spans
                .iter()
                .any(|(r, _)| json[r.clone()].contains("GoldLoad"))
        );

        let sql = "SELECT 'é' AS name -- note\nFROM dbo.orders";
        let spans = definition_highlights(PartKind::Sql, sql);
        assert_well_formed(sql, &spans);
        assert!(spans.iter().any(|(r, _)| &sql[r.clone()] == "SELECT"));

        assert!(definition_highlights(PartKind::Python, "import os").is_empty());
        assert!(definition_highlights(PartKind::Text, "plain").is_empty());
    }

    #[test]
    fn line_highlights_clip_spans_to_their_line() {
        let text = "/* a\nb */ x";
        let red = Theme::error();
        let spans = vec![(0..9, red)];
        let first = line_highlights(&spans, 0, "/* a");
        assert_eq!(
            first.iter().map(|(r, _)| r.clone()).collect::<Vec<_>>(),
            vec![0..4]
        );
        let second = line_highlights(&spans, 5, &text[5..]);
        assert_eq!(
            second.iter().map(|(r, _)| r.clone()).collect::<Vec<_>>(),
            vec![0..4]
        );
        assert!(line_highlights(&spans, 20, "later").is_empty());
    }

    fn part(kind: PartKind, text: &str) -> PartView {
        PartView::build((0, "p".into(), text.len(), 0), kind, text)
    }

    #[test]
    fn a_part_is_split_into_coloured_lines_once() {
        let view = part(PartKind::Json, "{\r\n  \"a\": 1\r\n}");
        assert_eq!(view.total_lines, 3);
        let lines: Vec<&str> = view.lines.iter().map(|l| l.text.as_ref()).collect();
        assert_eq!(lines, ["{", "  \"a\": 1", "}"]);
        assert!(!view.shortened);
        assert_eq!(view.widest, 1);
        assert!(!view.lines[1].highlights.is_empty());
        for line in &view.lines {
            for (range, _) in &line.highlights {
                assert!(range.start < range.end && range.end <= line.text.len());
                assert!(line.text.is_char_boundary(range.start));
                assert!(line.text.is_char_boundary(range.end));
            }
        }
    }

    #[test]
    fn a_very_long_line_is_cut_with_its_colours_and_says_so() {
        // One minified line, far past the line limit, with wide characters.
        let long = format!("\"{}\"", "é".repeat(MAX_LINE_CHARS * 2));
        let view = part(PartKind::Json, &long);
        assert!(view.shortened);
        assert_eq!(view.lines.len(), 1);
        let line = &view.lines[0];
        assert_eq!(line.text.chars().count(), MAX_LINE_CHARS + 1);
        assert!(line.text.ends_with('\u{2026}'));
        for (range, _) in &line.highlights {
            assert!(range.end <= line.text.len() - '\u{2026}'.len_utf8());
            assert!(line.text.is_char_boundary(range.end));
        }
    }

    #[test]
    fn a_very_long_part_is_prepared_only_up_to_the_byte_and_line_limits() {
        let line = "x".repeat(99);
        // Past the byte limit well before the line limit.
        let text = vec![line.as_str(); MAX_RENDERED_BYTES / 50].join("\n");
        assert!(text.len() > MAX_RENDERED_BYTES);
        let view = part(PartKind::Text, &text);
        assert_eq!(view.total_lines, MAX_RENDERED_BYTES / 50);
        assert!(view.lines.len() < view.total_lines);
        let shown: usize = view.lines.iter().map(|l| l.text.len() + 1).sum();
        assert!(shown <= MAX_RENDERED_BYTES + 1);
        // Many short lines stop at the line limit.
        let text = vec!["y"; MAX_RENDERED_LINES + 10].join("\n");
        let view = part(PartKind::Text, &text);
        assert_eq!(view.lines.len(), MAX_RENDERED_LINES);
        assert_eq!(view.total_lines, MAX_RENDERED_LINES + 10);
        assert!(!view.shortened);
    }
}
