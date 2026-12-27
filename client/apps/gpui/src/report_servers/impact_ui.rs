//! Which reports use a table, column, view or procedure.

use gpui_component::input::InputEvent;
use sqlly_ssrs::impact::{Lookup, search};
use sqlly_ssrs::sqlrefs::ObjectName;

use super::*;

impl ReportServersView {
    /// Opens the search on an object from the schema explorer, with what the
    /// database says about it. `None` when that could not be read.
    pub fn ask_about(
        &mut self,
        object: ObjectName,
        lookup: Option<Lookup>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.section = Section::Impact;
        self.mapping = None;
        self.object.update(cx, |state, cx| {
            state.set_value(object.display(), window, cx)
        });
        self.column
            .update(cx, |state, cx| state.set_value("", window, cx));
        self.asked = Some(ImpactTarget {
            object,
            column: None,
            lookup,
        });
        self.search(cx);
        self.search_pending = self.opened.is_none();
        cx.notify();
    }

    pub(super) fn on_impact_input(
        &mut self,
        _: &Entity<InputState>,
        event: &InputEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(event, InputEvent::PressEnter { .. }) {
            self.search(cx);
        }
    }

    pub(super) fn search(&mut self, cx: &mut Context<Self>) {
        let Some(object) = ObjectName::parse(&self.object.read(cx).value()) else {
            self.impact = None;
            cx.notify();
            return;
        };
        let column = self.column.read(cx).value().trim().to_owned();
        // Dependents were read for that one object.
        if self.asked.as_ref().is_some_and(|a| a.object != object) {
            self.asked = None;
        }
        let target = ImpactTarget {
            object,
            column: (!column.is_empty()).then_some(column),
            lookup: self.asked.as_ref().and_then(|a| a.lookup.clone()),
        };
        self.impact = self.opened.as_ref().map(|o| search(&o.inventory, &target));
        self.touch();
        cx.notify();
    }

    /// Why more reports may use the object than the grid shows.
    fn not_known(&self, impact: &Impact) -> Vec<String> {
        let asked = self.asked.as_ref().is_some_and(|a| a.lookup.is_some());
        let mut lines = Vec::new();
        if !impact.looked_up {
            lines.push(if asked {
                t("report_servers.impact.not_all_seen")
            } else {
                t("report_servers.impact.not_looked_up")
            });
        }
        if let Some(database) = &impact.looked_up_in {
            lines.push(tf(
                "report_servers.impact.same_name_hint",
                &[("database", database.clone())],
            ));
        }
        if !impact.maybe_views.is_empty() {
            lines.push(tf(
                "report_servers.impact.maybe_views",
                &[("count", count(impact.maybe_views.len()))],
            ));
        }
        lines
    }

    pub(super) fn render_impact(&self, cx: &mut Context<Self>) -> AnyElement {
        let through = self
            .asked
            .as_ref()
            .and_then(|a| a.lookup.as_ref())
            .filter(|lookup| !lookup.through.is_empty())
            .map(|lookup| {
                let names = lookup
                    .through
                    .iter()
                    .map(ObjectName::display)
                    .collect::<Vec<_>>();
                tf(
                    "report_servers.impact.through_hint",
                    &[("names", names.join(", "))],
                )
            });
        let form = page()
            .flex_none()
            .child(field(t("report_servers.impact.object_label"), &self.object))
            .child(field(t("report_servers.impact.column_label"), &self.column))
            .children(through.map(hint))
            .children(self.impact.iter().flat_map(|i| self.not_known(i)).map(hint))
            .child(
                row().child(
                    Button::new("report-impact-search")
                        .small()
                        .primary()
                        .label(t("report_servers.impact.search_button"))
                        .on_click(cx.listener(|this, _, _, cx| this.search(cx))),
                ),
            );
        let grid = |impact: &Impact, cx: &mut Context<Self>| {
            self.grid(&self.grids.impact, || rows::impact(impact), cx)
        };
        let body = match &self.impact {
            None => page()
                .child(hint(t("report_servers.impact.intro")))
                .into_any_element(),
            Some(impact) if impact.hits.is_empty() => div()
                .size_full()
                .flex()
                .flex_col()
                .child(
                    page()
                        .flex_none()
                        .child(heading(t("report_servers.impact.none_title")))
                        .child(hint(if impact.is_clear() {
                            t("report_servers.impact.none_body_clear")
                        } else {
                            t("report_servers.impact.none_body")
                        })),
                )
                .when(!impact.not_searched.is_empty(), |d| {
                    d.child(grid(impact, cx))
                })
                .into_any_element(),
            Some(impact) => grid(impact, cx),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(form)
            .child(body)
            .into_any_element()
    }
}
