//! Header, section tabs and the data, schema, index and version sections.

use super::*;
use crate::tooltip::AppTooltip as _;

impl LanceTableView {
    pub(super) fn render_header(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let mut version = resolved_version_text(self.resolved_version());
        if let Some(token) = self
            .checkout
            .as_ref()
            .map(|checkout| ref_token_text(&checkout.label))
        {
            version = format!("{token} / {version}");
        }
        // The breadcrumb is the one place the tab names its version; the
        // chip beside it says what the tab may change.
        let breadcrumb = format!("{} / {} / {}", self.profile.name, self.table, version);
        div()
            .flex()
            .flex_row()
            .items_center()
            // A narrow window (German at 600 points) puts the chip and
            // Refresh on a second line instead of squeezing the title to
            // nothing.
            .flex_wrap()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)))
            .border_b_1()
            .border_color(Theme::border())
            .child(
                div()
                    .flex_1()
                    .min_w(px(Theme::scaled(96.0)))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(px(Theme::font_size()))
                    .child(breadcrumb),
            )
            .child(access_chip(
                &self.access_chip(),
                self.profile.is_lance_remote(),
            ))
            .child(
                Button::new("lance-refresh")
                    .label(crate::localization::text("lance.table.refresh_button"))
                    .on_click(cx.listener(|this, _, _, cx| this.refresh_active(cx))),
            )
            .into_any_element()
    }

    pub(super) fn access_chip(&self) -> LanceAccessChip {
        LanceAccessChip::for_tab(&self.profile, self.version, self.checkout.as_ref())
    }

    /// Two levels in one row: the four groups as a quiet segmented switch
    /// (⌘1–⌘4), then the current group's sections as underline tabs. A
    /// section's panel adds at most one inner tab row below: three tiers.
    /// On a narrow window the switch first drops its shortcut hints, then
    /// the sections that still have no room move into a "More" menu.
    pub(super) fn render_tabs(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let current = self.section.group();
        let group_strip_focus = self.group_strip_focus.clone();
        let entity = cx.entity();
        let groups = move |compact: bool| {
            Self::render_group_switch(entity, current, group_strip_focus, compact)
        };
        let sections = current.sections();
        let selected = sections
            .iter()
            .position(|section| *section == self.section)
            .unwrap_or_default();
        let this = cx.entity();
        let access = self.access_chip();
        let cloud = self.profile.is_lance_remote();
        // Reads stay reachable on a read-only tab: Time Machine compares,
        // Ingestion previews and dry-runs, and Projects checks (exporting
        // lives in Browse). The note says up front that the writes there are
        // off, and why.
        let read_only_note = (current == LanceSectionGroup::Change)
            .then(|| access_reason(&access, cloud))
            .flatten()
            .map(|reason| {
                let note = crate::localization::text("lance.table.change_read_only_note");
                // The strip gives the note the room its tabs leave free, and
                // a line of its own under the tabs on a narrow window (see
                // `FitTabBar::note`). The tooltip carries the reason.
                move |inline: bool| {
                    div()
                        .id("lance-change-read-only")
                        .min_w_0()
                        .text_size(px(Theme::font_size_ratio(0.85)))
                        .text_color(Theme::text_dim())
                        .when(inline, |note| {
                            note.overflow_hidden().whitespace_nowrap().text_ellipsis()
                        })
                        .child(note.clone())
                        .app_tooltip_wrapping(format!("{note}\n\n{reason}"))
                        .into_any_element()
                }
            });
        crate::lance::tab_fit::FitTabBar::new(
            "lance-section-tabs",
            sections
                .iter()
                .map(|section| crate::localization::text(section_label_key(*section))),
            selected,
            crate::localization::text("lance.table.more_sections"),
            move |index, _, app| {
                if let Some(section) = sections.get(*index).copied() {
                    this.update(app, |this, cx| this.set_section(section, cx));
                }
            },
        )
        .prefix(move |compact| {
            div()
                .id("lance-section-groups-keys")
                .pr(px(Theme::scaled(12.0)))
                // A whole-point slot: on its own row above the tabs the
                // switch's unrounded height would put every row below it
                // on a half point.
                .when(compact, |slot| slot.min_w_0().max_w_full())
                .child(
                    crate::lance::view_support::whole_point_segments(groups(compact))
                        .when(compact, |slot| slot.flex_shrink_1().min_w_0().max_w_full()),
                )
                // The keys below group level, which the strip has no
                // room to print.
                .app_tooltip_wrapping(strip_keys_tooltip())
                .into_any_element()
        })
        .when_some(read_only_note, |bar, note| bar.note(note))
        .into_any_element()
    }

    /// The four groups as a segmented switch with ←/→/Home/End keys. The
    /// compact switch (a narrow window) leaves out the ⌘1–⌘4 hints.
    fn render_group_switch(
        this: Entity<Self>,
        current: LanceSectionGroup,
        focus: FocusHandle,
        compact: bool,
    ) -> AnyElement {
        let track = crate::segmented::segmented_track()
            .id("lance-section-groups")
            .track_focus(&focus)
            // Compact, the switch may be narrower than its labels (German
            // on a 600-point window): the segments share the row and cut
            // their labels rather than run past the panel edge.
            .when(compact, |track| {
                track.flex_shrink_1().min_w_0().max_w_full()
            })
            .children(LanceSectionGroup::ALL.into_iter().map(|group| {
                let this = this.clone();
                let shortcut = crate::keybindings::shortcut_glyphs(group_command_id(group));
                let label = crate::localization::text(group.label_key());
                crate::segmented::segment_shell(
                    ("lance-section-group", group.index()),
                    group == current,
                )
                .debug_selector(move || format!("lance-group-{}", group.index()))
                .gap(px(Theme::scaled(6.0)))
                .when(compact, |segment| {
                    segment.px(px(Theme::scaled(6.0))).min_w_0().flex_shrink_1()
                })
                .map(|segment| {
                    if compact {
                        segment.child(
                            div()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(label),
                        )
                    } else {
                        segment.child(label)
                    }
                })
                // The jump key rides along in dim, smaller text (no keycap
                // chip), so ⌘1–⌘4 are discoverable without hovering. It is
                // shown once, here; a tooltip repeating it adds nothing. A
                // narrow window drops it before any section tab has to go.
                .when(!compact && !shortcut.is_empty(), |segment| {
                    segment.child(
                        div()
                            .text_size(px(Theme::font_size_ratio(0.75)))
                            .text_color(Theme::text_dim())
                            .child(shortcut),
                    )
                })
                .on_mouse_down(gpui::MouseButton::Left, move |_, window, app| {
                    // A click does not focus the strip (no ring after a
                    // mouse press); the tab takes focus as before.
                    window.prevent_default();
                    this.update(app, |this, cx| this.show_group(group, cx));
                })
            }));
        crate::segmented::keyboard_track(
            track,
            current.index(),
            LanceSectionGroup::ALL.len(),
            move |index, _, app| {
                if let Some(group) = LanceSectionGroup::ALL.get(index).copied() {
                    this.update(app, |this, cx| this.show_group_from_strip(group, cx));
                }
            },
        )
        .into_any_element()
    }

    /// Creates the Browse → Export view on first visit and keeps it on the
    /// export panel. Any pending "Export rows…" scope is delivered by
    /// `deliver_pending_export` on the same render pass.
    pub(super) fn ensure_export_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.section != LanceSection::Export || self.export_view.is_some() {
            return;
        }
        let profile = self.profile.clone();
        let transfer_backend = Arc::new(NativeTransferBackend::new(profile.clone()));
        let view = cx.new(|cx| {
            LanceManagementView::new_with_mode(
                profile,
                self.table.clone(),
                self.version,
                transfer_backend,
                ManagementMode::ExportOnly,
                window,
                cx,
            )
        });
        let subscription = cx.subscribe_in(
            &view,
            window,
            |this, _view, event: &LanceManagementEvent, _window, cx| {
                this.handle_management_event(event, cx);
            },
        );
        self._subscriptions.push(subscription);
        self.export_view = Some(view);
    }

    pub(super) fn render_export(&mut self) -> AnyElement {
        self.export_view.as_ref().map_or_else(
            || div().flex_1().into_any_element(),
            |view| view.clone().into_any_element(),
        )
    }

    pub(super) fn render_schema(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let body = if let Some(error) = &self.schema_error {
            self.render_error(error, cx)
        } else if schema_has_no_fields(self.schema.as_ref()) {
            self.render_empty("lance.schema.no_fields")
        } else if let Some(grid) = &self.schema_grid {
            // As tall as the fields, so the panel ends under the last one.
            crate::lance::view_support::rows_sized_grid(grid, cx)
        } else {
            self.render_operation(LanceSection::Schema, cx)
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(self.render_inline_operation(LanceSection::Schema, cx))
            .child(self.render_schema_tools(cx))
            .child(body)
            .into_any_element()
    }

    pub(super) fn render_indexes(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let this = cx.entity();
        // The third tier (sub-tabs inside a section) is a size smaller than
        // the section strip, so the three tiers read as a hierarchy.
        let tabs = crate::lance::view_support::sub_tab_bar(
            "lance-indexes-subtabs",
            [
                crate::localization::text("lance.table.indexes_list_subtab"),
                crate::localization::text("lance.table.maintenance_subtab"),
            ],
            usize::from(self.indexes_maintenance),
            move |index, _, app| {
                this.update(app, |this, cx| {
                    this.indexes_maintenance = *index != 0;
                    cx.notify();
                })
            },
        );
        let body = if self.indexes_maintenance {
            match &self.maintenance_view {
                Some(view) => view.clone().into_any_element(),
                None => div().flex_1().into_any_element(),
            }
        } else if let Some(error) = &self.indexes_error {
            self.render_metadata_error(error, cx)
        } else if let Some(indexes) = &self.indexes {
            if indexes.indices.is_empty() {
                self.render_empty("lance.indexes.no_indexes")
            } else if let Some(grid) = &self.indexes_grid {
                div()
                    .flex_1()
                    .min_h_0()
                    .child(grid.clone())
                    .into_any_element()
            } else {
                self.render_operation(LanceSection::Indexes, cx)
            }
        } else {
            self.render_operation(LanceSection::Indexes, cx)
        };
        let status = (!self.indexes_maintenance)
            .then(|| self.render_inline_operation(LanceSection::Indexes, cx));
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(tabs)
            .children(status)
            .child(body)
            .into_any_element()
    }

    pub(super) fn render_versions(&mut self, cx: &mut Context<Self>) -> AnyElement {
        self.selected_version = self.versions_grid.as_ref().and_then(|grid| {
            selected_source_row(grid, cx)
                .and_then(|row| self.versions.as_ref()?.versions.get(row))
                .map(|version| version.version)
        });
        let open = self.selected_version.map(|version| {
            Button::new("lance-open-version")
                .label(crate::localization::text("lance.explorer.open_table"))
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.emit(LanceTableEvent::OpenVersion(version));
                }))
                .into_any_element()
        });
        // Comparing history is a read, so it starts here in Browse; the
        // comparison itself runs in Time Machine. A branch checkout does
        // not offer Time Machine.
        let compare = (!self.is_branch_checkout()).then(|| {
            let fewer_than_two = self
                .versions
                .as_ref()
                .is_some_and(|versions| versions.versions.len() < 2);
            super::super::view_support::disabled_because(
                Button::new("lance-compare-versions")
                    .label(crate::localization::text("lance.versions.compare_button"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        // A selected older version is compared with the
                        // current one; otherwise Time Machine's default pair.
                        match this.compare_target() {
                            Some(to) => this.compare_versions(None, to, cx),
                            None => this.set_section(LanceSection::TimeMachine, cx),
                        }
                    })),
                fewer_than_two
                    .then(|| crate::localization::text("lance.versions.compare_needs_two")),
            )
            .into_any_element()
        });
        let actions = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(6.0)))
            .children(compare)
            .children(open);
        let body = if let Some(error) = &self.versions_error {
            self.render_metadata_error(error, cx)
        } else if let Some(versions) = &self.versions {
            if versions.versions.is_empty() {
                self.render_empty("lance.versions.no_versions")
            } else if let Some(grid) = &self.versions_grid {
                div()
                    .flex_1()
                    .min_h_0()
                    .child(grid.clone())
                    .into_any_element()
            } else {
                self.render_operation(LanceSection::Versions, cx)
            }
        } else {
            self.render_operation(LanceSection::Versions, cx)
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(self.render_inline_operation(LanceSection::Versions, cx))
            .child(actions)
            .child(body)
            .into_any_element()
    }
}

fn section_label_key(section: LanceSection) -> &'static str {
    match section {
        LanceSection::Data => "lance.table.data_tab",
        LanceSection::Overview => "lance.table.overview_tab",
        LanceSection::Schema => "lance.table.schema_tab",
        LanceSection::Indexes => "lance.table.indexes_tab",
        LanceSection::Versions => "lance.table.versions_tab",
        LanceSection::Export => "lance.table.export_tab",
        LanceSection::Search => "lance.table.search_tab",
        LanceSection::Detective => "lance.table.detective_tab",
        LanceSection::SearchLab => "lance.table.search_lab_tab",
        LanceSection::IndexLab => "lance.table.index_lab_tab",
        LanceSection::Observatory => "lance.table.observatory_tab",
        LanceSection::Media => "lance.media.title",
        LanceSection::Management => "lance.table.management_tab",
        LanceSection::TimeMachine => "lance.table.time_machine_tab",
        LanceSection::Ingestion => "lance.table.ingestion_tab",
        LanceSection::Traces => "lance.table.traces_tab",
        LanceSection::Projects => "lance.table.projects_tab",
    }
}

/// The section strip's tooltip: the section and inner-tab keys and the
/// palette jumps, with the user's current inner-tab bindings.
fn strip_keys_tooltip() -> String {
    let first =
        crate::keybindings::shortcut_glyphs(crate::lance::inner_tabs::NUMBERED_TAB_COMMANDS[0]);
    let last = crate::keybindings::shortcut_glyphs(
        crate::lance::inner_tabs::NUMBERED_TAB_COMMANDS
            [crate::lance::inner_tabs::MAX_INNER_TABS - 1],
    );
    crate::localization::format(
        "lance.table.strip_keys_tooltip",
        &[("first_tab_key", first), ("last_tab_key", last)],
    )
}

/// The palette command (and shortcut) that shows `group`.
pub(crate) fn group_command_id(group: LanceSectionGroup) -> &'static str {
    match group {
        LanceSectionGroup::Browse => "lance.goToBrowse",
        LanceSectionGroup::Retrieve => "lance.goToRetrieve",
        LanceSectionGroup::Inspect => "lance.goToInspect",
        LanceSectionGroup::Change => "lance.goToChange",
    }
}

/// Why the tab cannot change data; `None` when it can. A `cloud`
/// connection is read-only for good, so it is not sent to a setting.
fn access_reason(chip: &LanceAccessChip, cloud: bool) -> Option<String> {
    match chip {
        LanceAccessChip::WritesEnabled => None,
        LanceAccessChip::ReadOnly => Some(crate::localization::text(if cloud {
            "lance.disabled_reason.cloud_read_only"
        } else {
            "lance.table.read_only_chip_tooltip"
        })),
        LanceAccessChip::Historical(version) => Some(crate::localization::format(
            "lance.table.historical_chip_tooltip",
            &[("version", &version.to_string())],
        )),
        LanceAccessChip::Checkout(name) => Some(crate::localization::format(
            "lance.table.checkout_chip_tooltip",
            &[("ref_name", name)],
        )),
    }
}

/// The header's access chip. Read-only is the safe default and reads quiet;
/// a tab that can write wears the warning colour for as long as it can.
/// The text carries the meaning; colour only reinforces it.
pub(super) fn access_chip(chip: &LanceAccessChip, cloud: bool) -> AnyElement {
    let (label, tooltip) = match chip {
        LanceAccessChip::WritesEnabled => (
            crate::engine_form::lance_write_enabled_breadcrumb(),
            crate::localization::text("lance.table.writes_enabled_chip_tooltip"),
        ),
        LanceAccessChip::Historical(_) => (
            crate::localization::text("lance.table.historical_chip"),
            access_reason(chip, cloud).unwrap_or_default(),
        ),
        LanceAccessChip::ReadOnly | LanceAccessChip::Checkout(_) => (
            crate::engine_form::lance_read_only_breadcrumb(),
            access_reason(chip, cloud).unwrap_or_default(),
        ),
    };
    // A status, not a control: no border or hover, an icon and text.
    // Read-only is quiet muted text; writable is the warning colour on a
    // faint warning tint so it stays visible for as long as it applies.
    // Bundled icons only: SQLLY's own lock and pencil glyphs (the wider
    // Lucide catalog is not embedded, so its pencil would draw blank).
    let (icon, color) = if chip.allows_writes() {
        (
            gpui_component::Icon::empty().path(crate::icon_catalog::AppIcon::Pencil.path()),
            Theme::warning(),
        )
    } else {
        (
            gpui_component::Icon::empty().path(crate::icon_catalog::AppIcon::Lock.path()),
            Theme::text_dim(),
        )
    };
    div()
        .id("lance-access-chip")
        .flex()
        .flex_row()
        .items_center()
        .gap(px(Theme::scaled(4.0)))
        .flex_shrink_0()
        .px(px(Theme::scaled(6.0)))
        .rounded(px(Theme::scaled(4.0)))
        .whitespace_nowrap()
        .text_size(px(Theme::font_size_ratio(0.85)))
        .text_color(color)
        .when(chip.allows_writes(), |chip| chip.bg(color.opacity(0.12)))
        .child(icon.size(px(Theme::font_size() * 0.85)))
        .child(label)
        .app_tooltip_wrapping(tooltip)
        .into_any_element()
}
