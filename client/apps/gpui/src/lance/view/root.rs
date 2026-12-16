//! The table tab's root: header, section tabs and the active section's body,
//! plus Alt+Left/Right section switching and ⌘1–⌘4 group jumps.

use super::*;
use crate::lance::model::{
    GoToLanceBrowse, GoToLanceChange, GoToLanceInspect, GoToLanceRetrieve, GoToLanceTab1,
    GoToLanceTab2, GoToLanceTab3, GoToLanceTab4, GoToLanceTab5, GoToLanceTab6,
};

impl Render for LanceTableView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.focus_pending {
            self.focus_pending = false;
            window.focus(&self.focus_handle, cx);
        }
        if self.strip_focus_pending {
            self.strip_focus_pending = false;
            // Deferred past this frame, so it wins over a section view that
            // focuses itself the first time it renders.
            let strip = self.group_strip_focus.clone();
            window.defer(cx, move |window, cx| window.focus(&strip, cx));
        }
        self.sync_selects(window, cx);
        self.sync_page_selects(window, cx);
        self.sync_role_selects(window, cx);
        self.sync_data_tools(window, cx);
        self.sync_schema_tools(window, cx);
        if !self.is_branch_checkout() {
            self.ensure_retrieval_views(window, cx);
            self.ensure_management_views(window, cx);
            self.ensure_export_view(window, cx);
            self.deliver_pending_export(cx);
            self.ensure_analysis_views(window, cx);
        }
        if self.new_table_mode {
            return self.render_new_table(window, cx);
        }
        self.ensure_workspace_views(window, cx);
        self.deliver_handoffs(window, cx);
        self.sync_inspector(cx);
        let body = match self.section {
            section if self.is_branch_checkout() && !branch_checkout_section(section) => {
                self.render_empty("lance.table.branch_checkout_section_unavailable")
            }
            LanceSection::Data => self.render_data(cx),
            LanceSection::Overview => self.render_overview(cx),
            LanceSection::Schema => self.render_schema(cx),
            LanceSection::Indexes => self.render_indexes(cx),
            LanceSection::Versions => self.render_versions(cx),
            LanceSection::Search => self.render_search(window, cx),
            LanceSection::Detective => self.render_detective(cx),
            LanceSection::SearchLab => self.render_search_lab(cx),
            LanceSection::IndexLab => self.render_index_lab(),
            LanceSection::Observatory => self.render_observatory(),
            LanceSection::Media => self.render_media(),
            LanceSection::Management => self.render_management(),
            LanceSection::Export => self.render_export(),
            LanceSection::TimeMachine => self.render_time_machine(),
            LanceSection::Ingestion | LanceSection::Traces | LanceSection::Projects => {
                self.render_workspace_section()
            }
        };
        let snapped_height =
            window.use_keyed_state("lance-table-snapped-height", cx, |_, _| None::<f32>);
        let height = *snapped_height.read(cx);
        let root = div()
            .flex()
            .flex_col()
            .w_full()
            .map(|root| match height {
                Some(height) => root.h(px(height)),
                None => root.h_full(),
            })
            .min_h_0()
            .bg(Theme::bg())
            .key_context("LanceTable")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &GoToLanceBrowse, _, cx| {
                this.show_group(LanceSectionGroup::Browse, cx)
            }))
            .on_action(cx.listener(|this, _: &GoToLanceRetrieve, _, cx| {
                this.show_group(LanceSectionGroup::Retrieve, cx)
            }))
            .on_action(cx.listener(|this, _: &GoToLanceInspect, _, cx| {
                this.show_group(LanceSectionGroup::Inspect, cx)
            }))
            .on_action(cx.listener(|this, _: &GoToLanceChange, _, cx| {
                this.show_group(LanceSectionGroup::Change, cx)
            }))
            // Escape is bound app-wide (to the tab switcher's cancel), so it
            // reaches the table as that action. A tool panel with its own
            // view handles it first; what bubbles here stops the table's own
            // work: a running plan request, then the section's search or
            // page load. With nothing to stop it goes on up.
            .on_action(
                cx.listener(|this, _: &crate::app::CancelTabSwitcher, _, cx| {
                    if !this.cancel_on_escape(cx) {
                        cx.propagate();
                    }
                }),
            )
            // ⌘⌥1–⌘⌥6: the tabs inside the current section.
            .on_action(cx.listener(|this, _: &GoToLanceTab1, _, cx| this.show_numbered_tab(0, cx)))
            .on_action(cx.listener(|this, _: &GoToLanceTab2, _, cx| this.show_numbered_tab(1, cx)))
            .on_action(cx.listener(|this, _: &GoToLanceTab3, _, cx| this.show_numbered_tab(2, cx)))
            .on_action(cx.listener(|this, _: &GoToLanceTab4, _, cx| this.show_numbered_tab(3, cx)))
            .on_action(cx.listener(|this, _: &GoToLanceTab5, _, cx| this.show_numbered_tab(4, cx)))
            .on_action(cx.listener(|this, _: &GoToLanceTab6, _, cx| this.show_numbered_tab(5, cx)))
            // The app binds Cmd/Ctrl+1–4 globally to the output-panel tabs,
            // and gpui ranks a context-free binding as matching at the
            // deepest level, so it outranks the `LanceTable` group bindings
            // wherever focus sits. A Lance tab has no output panel: the
            // output-tab actions bubbling up through it jump groups instead.
            .on_action(
                cx.listener(|this, _: &crate::app::SelectOutputResults, _, cx| {
                    this.show_group(LanceSectionGroup::Browse, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::app::SelectOutputMessages, _, cx| {
                    this.show_group(LanceSectionGroup::Retrieve, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::app::SelectOutputPlan, _, cx| {
                    this.show_group(LanceSectionGroup::Inspect, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::app::SelectOutputHistory, _, cx| {
                    this.show_group(LanceSectionGroup::Change, cx)
                }),
            )
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                let keystroke = &event.keystroke;
                if !keystroke.modifiers.alt
                    || keystroke.modifiers.control
                    || keystroke.modifiers.platform
                    || keystroke.modifiers.shift
                {
                    return;
                }
                let forward = match keystroke.key.as_str() {
                    "right" => true,
                    "left" => false,
                    _ => return,
                };
                let section = adjacent_section(this.section, forward);
                this.set_section(section, cx);
                cx.stop_propagation();
            }))
            // Read-only, historical and tag/branch checkout state is a chip
            // in the header row (its tooltip names the ref), not a banner.
            .child(self.render_header(cx))
            .child(self.render_tabs(cx))
            .child(body);
        // The app shell can hand the tab a height ending on a half point,
        // which leaves every bottom-anchored footer (Ingestion's Dry run and
        // Run and write) blurred on a 1x screen. The table measures where
        // its panel ends and stops at the whole point above it.
        let view = cx.entity_id();
        div()
            .relative()
            .size_full()
            .min_h_0()
            .bg(Theme::bg())
            .child(root)
            .child(
                gpui::canvas(
                    move |bounds: gpui::Bounds<gpui::Pixels>, window: &mut Window, cx: &mut App| {
                        let whole =
                            (f32::from(bounds.bottom()).floor() - f32::from(bounds.top())).max(0.0);
                        if *snapped_height.read(cx) != Some(whole) {
                            snapped_height.update(cx, |height, _| *height = Some(whole));
                            window.on_next_frame(move |_, cx| cx.notify(view));
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            )
            .into_any_element()
    }
}

/// Sections whose reads go through the tab's own (checkout-aware) backend.
fn branch_checkout_section(section: LanceSection) -> bool {
    matches!(
        section,
        LanceSection::Data
            | LanceSection::Overview
            | LanceSection::Schema
            | LanceSection::Indexes
            | LanceSection::Versions
            | LanceSection::Search
            // Not tied to the checked-out dataset.
            | LanceSection::Ingestion
            | LanceSection::Traces
            | LanceSection::Projects
    )
}
