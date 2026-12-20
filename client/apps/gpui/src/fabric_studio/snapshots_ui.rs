//! The Snapshots section: the pair pickers, the capture banner and the
//! comparison of two snapshots down to changed lines.

use super::*;

/// What the snapshot comparison lists, top to bottom. An open item is
/// followed by its metadata changes and one entry per changed file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DiffEntry {
    /// Change chips, notes and findings.
    Head,
    /// The row of item `ix` of the comparison.
    Item(usize),
    /// The metadata changes of open item `ix`.
    Meta(usize),
    /// Changed file `1` of open item `0`.
    Part(usize, usize),
    /// "No changes", when nothing differs.
    NoChanges,
    /// The page's bottom padding.
    Foot,
}

fn diff_entries(
    diff: &sqlly_fabric::snapshot::SnapshotDiff,
    filter: Option<ItemChange>,
    open: &BTreeSet<usize>,
) -> Vec<DiffEntry> {
    let mut entries = vec![DiffEntry::Head];
    for (ix, item) in diff_rows(diff, filter) {
        entries.push(DiffEntry::Item(ix));
        if open.contains(&ix) {
            if !item.metadata_changes.is_empty() {
                entries.push(DiffEntry::Meta(ix));
            }
            entries.extend((0..item.parts.len()).map(|part| DiffEntry::Part(ix, part)));
        }
    }
    if filter.is_none() && diff.items.len() == diff.count(ItemChange::Unchanged) {
        entries.push(DiffEntry::NoChanges);
    }
    entries.push(DiffEntry::Foot);
    entries
}

/// Snapshot comparison row metrics (unscaled), shared with the indent of
/// what a row expands into.
const DIFF_ROW_PAD: f32 = 8.0;

const DIFF_ROW_GAP: f32 = 10.0;

const DIFF_CHEVRON: f32 = 12.0;

const DIFF_KIND_WIDTH: f32 = 96.0;

/// Left edge of the name column in a snapshot comparison row: expanded
/// files and metadata lines start there.
fn diff_name_indent() -> gpui::Pixels {
    // Row border, padding, chevron, kind, glyph and the three gaps.
    px(1.0
        + Theme::scaled(DIFF_ROW_PAD + DIFF_CHEVRON + DIFF_KIND_WIDTH + 3.0 * DIFF_ROW_GAP)
        + Theme::inline_icon_size())
}

/// One diff line: the +/− in a fixed gutter beside the text, normal ink on a
/// full-width tint for changes, and the changed span of a replaced line
/// tinted more strongly. Long lines wrap under the text column.
fn diff_line_row(line: &DiffLine, partner: Option<&DiffLine>) -> Div {
    let (marker, row_bg, span_bg, text) = match line {
        DiffLine::Added(l) => (
            "+",
            Some(Theme::diff_added_bg()),
            Theme::diff_added_span_bg(),
            l,
        ),
        DiffLine::Removed(l) => (
            "−",
            Some(Theme::diff_removed_bg()),
            Theme::diff_removed_span_bg(),
            l,
        ),
        DiffLine::Same(l) => (" ", None, Theme::bg(), l),
    };
    let span = match (line, partner) {
        (DiffLine::Removed(b), Some(DiffLine::Added(a))) => changed_span(b, a).map(|(r, _)| r),
        (DiffLine::Added(a), Some(DiffLine::Removed(b))) => changed_span(b, a).map(|(_, r)| r),
        _ => None,
    }
    .filter(|r| !r.is_empty());
    let ink = if row_bg.is_some() {
        Theme::text()
    } else {
        Theme::text_dim()
    };
    // An empty line still takes a line's height.
    let text = if text.is_empty() {
        " ".to_string()
    } else {
        text.clone()
    };
    let styled = gpui::StyledText::new(text).with_highlights(span.map(|r| {
        (
            r,
            gpui::HighlightStyle {
                background_color: Some(span_bg),
                ..Default::default()
            },
        )
    }));
    div()
        .flex()
        .flex_row()
        .w_full()
        .text_color(ink)
        .when_some(row_bg, |d, bg| d.bg(bg))
        .child(div().w(s(22.0)).flex_none().pl(s(8.0)).child(marker))
        .child(div().flex_1().min_w_0().pr(s(8.0)).child(styled))
}

fn change_key(c: ItemChange) -> &'static str {
    match c {
        ItemChange::Added => "fabric_studio.snapshots.change_added",
        ItemChange::Removed => "fabric_studio.snapshots.change_removed",
        ItemChange::Renamed => "fabric_studio.snapshots.change_renamed",
        ItemChange::Modified => "fabric_studio.snapshots.change_modified",
        ItemChange::Inaccessible => "fabric_studio.snapshots.change_inaccessible",
        ItemChange::NotCompared => "fabric_studio.snapshots.change_not_compared",
        ItemChange::Unchanged => "fabric_studio.snapshots.change_unchanged",
    }
}

enum Shown<'a> {
    /// A line and its index in the diff.
    Line(usize, &'a DiffLine),
    /// A folded run of `len` unchanged lines starting at line `start`.
    Gap { start: usize, len: usize },
}

/// Keeps `context` unchanged lines around each change and folds the rest,
/// except runs whose first line `open` reports as opened.
fn collapse_context(
    lines: &[DiffLine],
    context: usize,
    open: impl Fn(usize) -> bool,
) -> Vec<Shown<'_>> {
    let changed: Vec<bool> = lines
        .iter()
        .map(|l| !matches!(l, DiffLine::Same(_)))
        .collect();
    let keep: Vec<bool> = (0..lines.len())
        .map(|i| {
            let lo = i.saturating_sub(context);
            let hi = (i + context + 1).min(lines.len());
            changed[lo..hi].iter().any(|c| *c)
        })
        .collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if keep[i] {
            out.push(Shown::Line(i, &lines[i]));
            i += 1;
            continue;
        }
        let start = i;
        while i < lines.len() && !keep[i] {
            i += 1;
        }
        if open(start) {
            out.extend((start..i).map(|k| Shown::Line(k, &lines[k])));
        } else {
            out.push(Shown::Gap {
                start,
                len: i - start,
            });
        }
    }
    out
}

impl FabricStudioView {
    pub(super) fn snapshot_label(&self, snap: &Snapshot) -> String {
        match snap.label.as_str() {
            SAMPLE_BEFORE_LABEL => t("fabric_studio.snapshots.sample_yesterday"),
            SAMPLE_AFTER_LABEL => t("fabric_studio.snapshots.sample_now"),
            environments::SAMPLE_PROD_LABEL => t("fabric_studio.environments.sample_prod_snapshot"),
            other => other.to_string(),
        }
    }

    pub(super) fn render_snapshots(&self, cx: &mut Context<Self>) -> AnyElement {
        if matches!(self.state.mode, Mode::Idle) {
            return self.render_not_loaded(cx);
        }
        let live = matches!(self.state.mode, Mode::Live { .. });
        let capturing = self.state.capture.is_loading();
        let capture_hint = if !live {
            Some(t("fabric_studio.snapshots.capture_needs_live_hint"))
        } else if self.state.selected.is_none() {
            Some(t("fabric_studio.header.select_item_first"))
        } else {
            None
        };
        // The button and its reason wrap together as one unit.
        let capture = div()
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .gap(s(8.0))
            .child(primary_button(
                Button::new("fabric-snap-capture")
                    .small()
                    .label(match (capturing, self.state.progress.capture) {
                        (true, Some((done, total))) => tf(
                            "fabric_studio.snapshots.capturing_progress",
                            &[
                                ("done", done.to_string().as_str()),
                                ("total", total.to_string().as_str()),
                            ],
                        ),
                        (true, None) => t("fabric_studio.snapshots.capturing"),
                        (false, _) => t("fabric_studio.snapshots.capture"),
                    })
                    .tooltip(if live {
                        t("fabric_studio.snapshots.capture_tooltip")
                    } else {
                        t("fabric_studio.snapshots.capture_needs_live")
                    })
                    .on_click(cx.listener(|this, _, _, cx| this.capture_snapshot(cx))),
                capture_hint.is_some() || capturing,
            ))
            .when_some(capture_hint, |d, hint| d.child(disabled_reason(hint)));
        let header = self
            .section_header(Section::Snapshots, cx)
            .when_some(self.state.snapshots_workspace(), |d, ws| {
                d.child(workspace_scope(&[&ws]))
            })
            .child(div().flex_1())
            .child(capture)
            .child(
                Button::new("fabric-snap-delete")
                    .small()
                    .outline()
                    .disabled(self.state.after.is_none())
                    .label(t("fabric_studio.snapshots.delete_snapshot"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(ix) = this.state.after
                            && this.state.remove_snapshot(ix)
                        {
                            #[cfg(not(target_arch = "wasm32"))]
                            if matches!(this.state.mode, Mode::Live { .. }) {
                                this.save_snapshots(cx);
                            }
                            cx.notify();
                        }
                    })),
            )
            .child(
                Button::new("fabric-snap-report")
                    .small()
                    .outline()
                    .disabled(self.state.diff.is_none())
                    .label(t("fabric_studio.snapshots.copy_report"))
                    .on_click(cx.listener(|this, _, _, cx| this.copy_report(cx))),
            );

        // Each select carries its snapshot's size and capture time as
        // muted text, so no separate summary rows repeat the choice.
        let picker = |label: String, state: &Entity<SnapshotPicker>, chosen: Option<usize>| {
            let snap = chosen.and_then(|ix| self.state.snapshots.get(ix));
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(s(8.0))
                .child(div().text_color(Theme::text_dim()).child(label))
                .child(
                    div().w(s(260.0)).child(
                        Select::new(state)
                            .small()
                            .menu_width(s(380.0))
                            .placeholder(t("fabric_studio.snapshots.choose")),
                    ),
                )
                .when_some(snap, |d, snap| {
                    d.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(s(6.0))
                            .text_color(Theme::text_dim())
                            .child(tf(
                                "fabric_studio.snapshots.item_count",
                                &[("count", &snap.items.len().to_string())],
                            ))
                            .when(!snap.complete, |d| {
                                d.child(
                                    div()
                                        .text_color(Theme::text())
                                        .child(t("fabric_studio.snapshots.partial")),
                                )
                            })
                            .child(
                                div()
                                    .font_family(mono())
                                    .whitespace_nowrap()
                                    .child(utc(snap.captured_at)),
                            ),
                    )
                })
        };
        let can_swap = self.state.before.is_some() && self.state.after.is_some();
        let pickers = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(s(16.0))
            .px(s(16.0))
            .py(s(8.0))
            .border_b_1()
            .border_color(Theme::border())
            .child(picker(
                t("fabric_studio.snapshots.before"),
                &self.snap_before,
                self.state.before,
            ))
            .child(picker(
                t("fabric_studio.snapshots.after"),
                &self.snap_after,
                self.state.after,
            ))
            .child(
                Button::new("fabric-snap-swap")
                    .small()
                    .outline()
                    .label(t("fabric_studio.snapshots.swap"))
                    .tooltip(t("fabric_studio.snapshots.swap_tooltip"))
                    .disabled(!can_swap)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.state.swap_pair();
                        cx.notify();
                    })),
            );

        let body: AnyElement = if self.state.snapshots.is_empty() {
            self.render_center_state(
                AppIcon::History,
                t("fabric_studio.snapshots.empty_title"),
                t("fabric_studio.snapshots.empty_body"),
                None,
            )
        } else {
            self.render_snapshot_diff(cx)
        };
        // A failed capture is a notice above whatever is on show: it is
        // seen before the first snapshot exists, and never hides a
        // comparison.
        let capture_failed = match &self.state.capture {
            Load::Failed(f) => Some(self.render_capture_failure(f, cx)),
            _ => None,
        };

        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .when_some(capture_failed, |d, banner| d.child(banner))
            .when(!self.state.snapshots.is_empty(), |d| d.child(pickers))
            .when(live, |d| {
                d.child(
                    div()
                        .px(s(16.0))
                        .py(s(4.0))
                        .min_w_0()
                        .whitespace_normal()
                        .text_size(px(Theme::font_size_ratio(0.88)))
                        .text_color(Theme::text_dim())
                        .child(t("fabric_studio.snapshots.stored_locally_note")),
                )
            })
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }

    /// Why the last capture failed, as a strip under the header: what went
    /// wrong, the failure's one action (Retry, or Entra accounts for a
    /// sign-in problem) and Dismiss.
    fn render_capture_failure(&self, failure: &Failure, cx: &mut Context<Self>) -> Div {
        let (title, body) = failure_text(failure);
        let mark = match failure.severity() {
            Severity::Error => glyph(IconName::CircleX, Theme::error()),
            Severity::Warning | Severity::Info => glyph(IconName::TriangleAlert, Theme::warning()),
        };
        let action = match failure.action() {
            FailureAction::ManageAccounts => Some(
                Button::new("fabric-capture-failed-accounts")
                    .small()
                    .outline()
                    .label(t("fabric_studio.toolbar.manage_accounts"))
                    .on_click(
                        cx.listener(|_, _, _, cx| cx.emit(FabricStudioEvent::ManageAccounts)),
                    ),
            ),
            FailureAction::Retry => Some(
                Button::new("fabric-capture-failed-retry")
                    .small()
                    .outline()
                    .label(t("fabric_studio.errors.retry"))
                    .on_click(cx.listener(|this, _, _, cx| this.retry(&RetryTarget::Capture, cx))),
            ),
            FailureAction::None => None,
        };
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(s(8.0))
            .px(s(16.0))
            .py(s(8.0))
            .border_b_1()
            .border_color(Theme::border())
            .child(div().flex_none().child(mark))
            .child(
                div()
                    .flex_1()
                    .min_w(s(200.0))
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(Theme::text())
                            .child(title),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(Theme::text_dim())
                            .child(body),
                    ),
            )
            .children(action)
            .child(
                Button::new("fabric-capture-failed-dismiss")
                    .small()
                    .ghost()
                    .label(t("fabric_studio.snapshots.capture_failed_dismiss"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.state.dismiss_capture_failure();
                        cx.notify();
                    })),
            )
    }

    /// One change-count chip. `on_click` is the filter a click sets, `None`
    /// for a chip that does nothing (empty, or All while already active); an
    /// active chip that can be cleared shows a close mark.
    fn change_chip(
        &self,
        ix: usize,
        label: String,
        count: Option<usize>,
        chip: ChipState,
        on_click: Option<Option<ItemChange>>,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let on = chip == ChipState::Active;
        let clearable = on_click.is_some();
        div()
            .id(("fabric-change-count", ix))
            .flex()
            .flex_row()
            .items_center()
            .gap(s(6.0))
            .h(rems(CONTROL_REMS))
            .px(s(8.0))
            .rounded(s(4.0))
            .border_1()
            // An empty chip drops its border rather than show a faint one
            // below the 3:1 indicator bar.
            .border_color(match chip {
                ChipState::Active => Theme::accent(),
                ChipState::Available => Theme::border(),
                ChipState::Empty => gpui::transparent_black(),
            })
            .when(on, |c| c.bg(Theme::selection_fill()))
            .text_color(match chip {
                ChipState::Empty => Theme::control_disabled_text(),
                _ => Theme::text(),
            })
            .when_some(on_click, |c, filter| {
                c.cursor_pointer()
                    .hover(|st| st.bg(Theme::row_hover()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.state.set_change_filter(filter);
                        cx.notify();
                    }))
            })
            .child(
                div()
                    .when(on, |c| c.font_weight(FontWeight::SEMIBOLD))
                    .child(label),
            )
            .when_some(count, |c, n| {
                c.child(
                    div()
                        .font_family(mono())
                        .when(chip == ChipState::Available, |c| {
                            c.text_color(Theme::text_dim())
                        })
                        .child(n.to_string()),
                )
            })
            .when(on && clearable, |c| {
                c.child(
                    Icon::new(IconName::Close)
                        .size(s(11.0))
                        .text_color(Theme::text_dim()),
                )
            })
    }

    fn render_snapshot_diff(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(d) = &self.state.diff else {
            if self.state.diff_pending {
                // Being compared on a background thread.
                return self
                    .render_pane_empty(t("fabric_studio.snapshots.comparing_pair"), String::new());
            }
            return self.render_pane_empty(
                t("fabric_studio.snapshots.pick_pair_title"),
                t("fabric_studio.snapshots.pick_pair_body"),
            );
        };
        let signature = (
            self.generation,
            self.state.diff_rev,
            self.state.change_filter,
        );
        let entries = self.diff_list.sync(
            signature,
            diff_entries(d, self.state.change_filter, &self.state.expanded_diffs),
        );
        // The keyboard cursor stays in view as it moves.
        let cursor = self.state.diff_cursor;
        if self.diff_cursor_shown.replace(cursor) != cursor
            && let Some(at) = cursor
            && let Some(pos) = entries.iter().position(|e| *e == DiffEntry::Item(at))
        {
            self.diff_list.reveal(pos);
        }
        // One virtual list: a comparison of thousands of items, or an
        // item with many changed files, builds only what is in view.
        div()
            .id("fabric-diff-scroll")
            .size_full()
            .child(
                gpui::list(
                    self.diff_list.state(),
                    cx.processor(move |this, ix: usize, _window, cx| match entries.get(ix) {
                        Some(entry) => this.render_diff_entry(*entry, cx),
                        None => div().into_any_element(),
                    }),
                )
                .size_full(),
            )
            .into_any_element()
    }

    /// One entry of the snapshot comparison, inside the page's side padding
    /// and width limit. Entries sit 8 px apart, as the rows of one column.
    fn render_diff_entry(&self, entry: DiffEntry, cx: &mut Context<Self>) -> AnyElement {
        let Some(d) = &self.state.diff else {
            return div().into_any_element();
        };
        let indent = diff_name_indent();
        let block = match entry {
            DiffEntry::Head => return self.render_diff_head(d, cx),
            DiffEntry::Foot => return div().h(s(16.0)).into_any_element(),
            DiffEntry::Item(ix) => d
                .items
                .get(ix)
                .map(|item| self.render_diff_item(ix, item, cx).into_any_element()),
            DiffEntry::Meta(ix) => d.items.get(ix).map(|item| {
                div()
                    .flex()
                    .flex_col()
                    .gap(s(8.0))
                    .children(item.metadata_changes.iter().map(|(field, before, after)| {
                        div()
                            .pl(indent)
                            .text_color(Theme::text_dim())
                            .whitespace_normal()
                            .child(code_text(tf(
                                "fabric_studio.snapshots.metadata_change",
                                &[
                                    ("field", field.as_str()),
                                    ("before", code(before).as_str()),
                                    ("after", code(after).as_str()),
                                ],
                            )))
                    }))
                    .into_any_element()
            }),
            DiffEntry::Part(ix, part_ix) => d
                .items
                .get(ix)
                .and_then(|item| item.parts.get(part_ix))
                .map(|part| {
                    self.render_part_change(ix, part_ix, part, indent, cx)
                        .into_any_element()
                }),
            DiffEntry::NoChanges => Some(
                div()
                    .text_color(Theme::text_dim())
                    .child(t("fabric_studio.snapshots.no_changes"))
                    .into_any_element(),
            ),
        };
        div()
            .px(s(16.0))
            .pt(s(8.0))
            .max_w(s(SECTION_MAX_WIDTH))
            .children(block)
            .into_any_element()
    }

    /// The top of the comparison: the change chips, the notes about what
    /// was compared, and the environment findings.
    fn render_diff_head(
        &self,
        d: &sqlly_fabric::snapshot::SnapshotDiff,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let active = self.state.change_filter;
        let changed = d.items.len() - d.count(ItemChange::Unchanged);
        let all_state = ChipState::all(active);
        let mut chips = div()
            .id("fabric-change-chips")
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(s(6.0))
            .p(s(1.0))
            .rounded(s(6.0))
            .track_focus(&self.chips_focus)
            .tab_stop(true)
            .border_1()
            .border_color(gpui::transparent_black())
            .focus_visible(|st| st.border_color(Theme::accent()))
            // Left/Right step the filter, like a segmented control.
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _w, cx| {
                let ks = &ev.keystroke;
                if ks.modifiers.modified() {
                    return;
                }
                let delta = match ks.key.as_str() {
                    "left" => -1,
                    "right" => 1,
                    _ => return,
                };
                if this.state.step_change_filter(delta) {
                    cx.notify();
                }
                cx.stop_propagation();
            }))
            .child(self.change_chip(
                0,
                t("fabric_studio.snapshots.chip_all"),
                Some(changed),
                all_state,
                (all_state != ChipState::Active).then_some(None),
                cx,
            ));
        for (ix, change) in state::CHIP_ORDER.into_iter().enumerate() {
            let n = d.count(change);
            let chip = ChipState::of(change, n, active);
            let on_click = match chip {
                ChipState::Active => Some(None),
                ChipState::Available => Some(Some(change)),
                ChipState::Empty => None,
            };
            if change == ItemChange::Unchanged {
                // The one chip that lists items that did not change sits
                // apart, after a hairline.
                chips = chips
                    .child(div().w(px(1.0)).h(s(16.0)).mx(s(4.0)).bg(Theme::border()))
                    .child(self.change_chip(
                        ix + 1,
                        tf(
                            "fabric_studio.snapshots.show_unchanged",
                            &[("count", &n.to_string())],
                        ),
                        None,
                        chip,
                        on_click,
                        cx,
                    ));
            } else {
                chips = chips.child(self.change_chip(
                    ix + 1,
                    t(change_key(change)),
                    Some(n),
                    chip,
                    on_click,
                    cx,
                ));
            }
        }

        let note = |mark: Icon, text: String| {
            div()
                .flex()
                .flex_row()
                .gap(s(6.0))
                .items_start()
                .child(div().flex_none().pt(s(3.0)).child(mark))
                .child(div().flex_1().min_w_0().whitespace_normal().child(text))
        };
        let col = div()
            .flex()
            .flex_col()
            .pt(s(16.0))
            .gap(s(8.0))
            .child(chips)
            .when(self.state.before_is_newer(), |c| {
                c.child(note(
                    glyph(IconName::TriangleAlert, Theme::warning()),
                    t("fabric_studio.snapshots.before_newer_note"),
                ))
            })
            .when(d.count(ItemChange::NotCompared) > 0, |c| {
                c.child(note(
                    Icon::empty()
                        .path(AppIcon::Info.path())
                        .size(px(Theme::inline_icon_size()))
                        .text_color(Theme::text_dim()),
                    t("fabric_studio.snapshots.not_compared_note"),
                ))
            })
            .when(d.partial, |c| {
                c.child(note(
                    glyph(IconName::TriangleAlert, Theme::warning()),
                    t("fabric_studio.snapshots.partial_note"),
                ))
            })
            .when(!d.same_workspace, |c| {
                c.child(
                    div()
                        .whitespace_normal()
                        .text_color(Theme::text_dim())
                        .child(t(
                            if d.items
                                .iter()
                                .any(|i| i.basis == MatchBasis::DeploymentPipeline)
                            {
                                "fabric_studio.environments.snapshot_pipeline_note"
                            } else {
                                "fabric_studio.snapshots.cross_workspace_note"
                            },
                        )),
                )
            })
            .children(
                self.render_env_findings(
                    t("fabric_studio.environments.snapshot_findings_title"),
                    &self.state.envs.snapshot_findings,
                    &self
                        .state
                        .after
                        .and_then(|ix| self.state.snapshots.get(ix))
                        .map(|snap| snap.as_ref())
                        .into_iter()
                        .collect::<Vec<_>>(),
                ),
            );
        div()
            .px(s(16.0))
            .max_w(s(SECTION_MAX_WIDTH))
            .child(col)
            .into_any_element()
    }

    /// One changed item's row; a click opens or closes its changes.
    fn render_diff_item(
        &self,
        ix: usize,
        item: &sqlly_fabric::snapshot::ItemDiff,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let expanded = self.state.expanded_diffs.contains(&ix);
        let ring = self.list_focused && self.state.diff_cursor == Some(ix);
        let name = match (&item.before_name, &item.after_name, item.change) {
            (Some(b), Some(a), ItemChange::Renamed) => format!("{b} → {a}"),
            (_, Some(a), _) => a.clone(),
            (Some(b), None, _) => b.clone(),
            _ => String::new(),
        };
        let expandable = !item.parts.is_empty() || !item.metadata_changes.is_empty();
        // One changed file shows its path; more show a count.
        let parts_label = match item.parts.as_slice() {
            [] => None,
            [one] => Some((one.path.clone(), true)),
            many => Some((
                tf(
                    "fabric_studio.snapshots.parts_changed",
                    &[("count", &many.len().to_string())],
                ),
                false,
            )),
        };
        div()
            .id(("fabric-diff-item", ix))
            .flex()
            .flex_row()
            .items_center()
            .gap(s(DIFF_ROW_GAP))
            .h(px(Theme::row_height()))
            .px(s(DIFF_ROW_PAD))
            .rounded(s(4.0))
            .border_1()
            .border_color(focus_ring(ring))
            .when(expandable, |d| {
                d.cursor_pointer().hover(|st| st.bg(Theme::row_hover()))
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                window.focus(&this.focus_handle, cx);
                this.state.diff_cursor = Some(ix);
                if !this.state.expanded_diffs.remove(&ix) {
                    this.state.expanded_diffs.insert(ix);
                }
                cx.notify();
            }))
            .child(div().w(s(DIFF_CHEVRON)).flex_none().child(if expandable {
                icon(
                    if expanded {
                        AppIcon::ChevronDown
                    } else {
                        AppIcon::ChevronRight
                    },
                    Theme::text_dim(),
                )
                .into_any_element()
            } else {
                div().into_any_element()
            }))
            // The kind is context; the name outranks it.
            .child(
                div()
                    .w(s(DIFF_KIND_WIDTH))
                    .flex_none()
                    .text_color(Theme::text_dim())
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .child(t(change_key(item.change))),
            )
            .child(
                div()
                    .flex_none()
                    .child(icon(item_icon(&item.item_type), Theme::text_dim())),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(s(6.0))
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .text_color(Theme::text())
                            .child(name),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_color(Theme::text_dim())
                            .child(item_type_label(&item.item_type)),
                    ),
            )
            .when(item.basis == MatchBasis::NameAndTypeCandidate, |d| {
                d.child(
                    div()
                        .flex_none()
                        .text_color(Theme::text_dim())
                        .child(t("fabric_studio.snapshots.name_match_candidate")),
                )
            })
            .when(item.basis == MatchBasis::DeploymentPipeline, |d| {
                d.child(
                    div()
                        .flex_none()
                        .text_color(Theme::text_dim())
                        .child(t("fabric_studio.environments.paired_by_pipeline")),
                )
            })
            .when_some(parts_label, |d, (label, is_path)| {
                d.child(
                    div()
                        .min_w_0()
                        .max_w(s(320.0))
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .text_color(Theme::text_dim())
                        .when(is_path, |d| d.font_family(mono()))
                        .child(label),
                )
            })
    }

    /// One changed definition file. Lines wrap under a fixed +/− gutter so
    /// nothing runs past the block's border; added and removed lines carry a
    /// full-width tint (as in Compare Cells) and a replaced line's changed
    /// span a stronger one.
    pub(super) fn render_part_change(
        &self,
        item_ix: usize,
        part_ix: usize,
        part: &sqlly_fabric::snapshot::PartChange,
        indent: gpui::Pixels,
        cx: &mut Context<Self>,
    ) -> Div {
        let kind = match part.kind {
            PartChangeKind::Added => t("fabric_studio.snapshots.part_added"),
            PartChangeKind::Removed => t("fabric_studio.snapshots.part_removed"),
            PartChangeKind::Modified => t("fabric_studio.snapshots.part_modified"),
        };
        let mut block = div()
            .ml(indent)
            .mb(s(6.0))
            .flex()
            .flex_col()
            .overflow_hidden()
            .border_1()
            .border_color(Theme::border())
            .rounded(s(4.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(s(8.0))
                    .px(s(8.0))
                    .py(s(4.0))
                    .border_b_1()
                    .border_color(Theme::border())
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .font_family(mono())
                            .child(part.path.clone()),
                    )
                    .child(div().flex_none().text_color(Theme::text_dim()).child(kind)),
            );
        let mut lines = div().flex().flex_col().font_family(mono()).py(s(4.0));
        let note = |text: String| {
            div()
                .px(s(8.0))
                .font_family(Theme::font_family())
                .text_color(Theme::text_dim())
                .whitespace_normal()
                .child(text)
        };
        match &part.diff {
            None => {
                lines = lines.child(note(t("fabric_studio.snapshots.binary_changed")));
            }
            Some(LineDiff::TooLarge {
                before_lines,
                after_lines,
            }) => {
                lines = lines.child(note(tf(
                    "fabric_studio.snapshots.too_large",
                    &[
                        ("before", &before_lines.to_string()),
                        ("after", &after_lines.to_string()),
                    ],
                )));
            }
            Some(LineDiff::Lines(ls)) => {
                let partners = pair_changed_lines(ls);
                let opened = |start: usize| {
                    self.state
                        .expanded_folds
                        .contains(&(item_ix, part_ix, start))
                };
                for shown in collapse_context(ls, 3, opened) {
                    lines = lines.child(match shown {
                        Shown::Line(at, line) => {
                            diff_line_row(line, partners[at].map(|p| &ls[p])).into_any_element()
                        }
                        Shown::Gap { start, len } => div()
                            .px(s(4.0))
                            .font_family(Theme::font_family())
                            .child(
                                Button::new((
                                    "fabric-diff-fold",
                                    item_ix * 1_000_000 + part_ix * 10_000 + start,
                                ))
                                .xsmall()
                                .ghost()
                                .label(tf(
                                    "fabric_studio.snapshots.show_unchanged_lines",
                                    &[("count", &len.to_string())],
                                ))
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.state.toggle_fold(item_ix, part_ix, start);
                                        cx.notify();
                                    },
                                )),
                            )
                            .into_any_element(),
                    });
                }
            }
        }
        block = block.child(lines);
        block
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_comparison_lists_an_open_item_s_changes_under_its_row() {
        let mut state = StudioState::new();
        state.load_sample(Utc::now());
        let diff = state
            .diff
            .as_ref()
            .expect("the sample compares two snapshots");
        let rows = diff_rows(diff, None);
        let closed = diff_entries(diff, None, &BTreeSet::new());
        assert_eq!(closed.len(), rows.len() + 2, "head, a row per change, foot");
        assert_eq!(closed.first(), Some(&DiffEntry::Head));
        assert_eq!(closed.last(), Some(&DiffEntry::Foot));

        let (ix, item) = rows
            .iter()
            .find(|(_, item)| !item.parts.is_empty())
            .expect("a change with changed files");
        let open = diff_entries(diff, None, &BTreeSet::from([*ix]));
        let extra = item.parts.len() + usize::from(!item.metadata_changes.is_empty());
        assert_eq!(open.len(), closed.len() + extra);
        let at = open
            .iter()
            .position(|e| *e == DiffEntry::Item(*ix))
            .unwrap();
        assert_eq!(open[at + extra], DiffEntry::Part(*ix, item.parts.len() - 1));
        // Opening a row replaces nothing but its own entries, so the list
        // keeps its scroll position.
        assert_eq!(
            entry_list::changed_span(&closed, &open),
            Some((at + 1..at + 1, extra))
        );

        // A filter with no match lists nothing, and does not claim "no
        // changes" for the whole comparison.
        let unchanged_only = diff_entries(diff, Some(ItemChange::Unchanged), &BTreeSet::new());
        assert!(!unchanged_only.contains(&DiffEntry::NoChanges));
    }

    #[test]
    fn context_collapse_keeps_changes_and_folds_runs() {
        let mut lines: Vec<DiffLine> = (0..20).map(|i| DiffLine::Same(i.to_string())).collect();
        lines[10] = DiffLine::Added("x".into());
        let gaps = |shown: &[Shown]| -> Vec<(usize, usize)> {
            shown
                .iter()
                .filter_map(|s| match s {
                    Shown::Gap { start, len } => Some((*start, *len)),
                    Shown::Line(..) => None,
                })
                .collect()
        };
        let shown = collapse_context(&lines, 2, |_| false);
        assert_eq!(gaps(&shown), vec![(0, 8), (13, 7)]);
        assert_eq!(
            shown
                .iter()
                .filter(|s| matches!(s, Shown::Line(..)))
                .count(),
            5
        );
        // Opening the first fold shows its lines in place, in order.
        let shown = collapse_context(&lines, 2, |start| start == 0);
        assert_eq!(gaps(&shown), vec![(13, 7)]);
        let at: Vec<usize> = shown
            .iter()
            .filter_map(|s| match s {
                Shown::Line(i, _) => Some(*i),
                Shown::Gap { .. } => None,
            })
            .collect();
        assert_eq!(at, (0..13).collect::<Vec<_>>());
    }
}
