//! A "New Lance table" tab: opened from a LanceDB connection (explorer menu
//! or command palette) before any table exists, it shows only the Tables
//! create form of the Management panel. Nothing is read until a table is
//! created; the app then opens the new table in its own tab.

use super::*;

impl LanceTableView {
    pub fn for_new_table(
        profile: ConnectionProfile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let backend: Arc<dyn LanceBackend> = Arc::new(
            super::super::backend::NativeLanceBackend::new(profile.clone()),
        );
        let mut view = Self::build(backend, profile, String::new(), None, window, cx);
        view.new_table_mode = true;
        view.section = LanceSection::Management;
        view
    }

    /// Whether this tab is the table-less "New Lance table" form.
    pub fn is_new_table(&self) -> bool {
        self.new_table_mode
    }

    pub(super) fn render_new_table(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .size_full()
            .min_h_0()
            .bg(Theme::bg())
            .track_focus(&self.focus_handle)
            // The same access chip as a table tab's header: quiet
            // "Read-only" (with its reason on hover) or "Writes enabled".
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(Theme::scaled(8.0)))
                    .px(px(Theme::scaled(12.0)))
                    .py(px(Theme::scaled(8.0)))
                    .border_b_1()
                    .border_color(Theme::border())
                    .child(
                        div()
                            .min_w_0()
                            .text_size(px(Theme::font_size()))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(Theme::text())
                            .child(crate::localization::format(
                                "lance.table.new_table_heading",
                                &[("connection_name", &self.profile.name)],
                            )),
                    )
                    .child(super::render::access_chip(
                        &self.access_chip(),
                        self.profile.is_lance_remote(),
                    )),
            )
            .child(self.render_management())
            .into_any_element()
    }
}
