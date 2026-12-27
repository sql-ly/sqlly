//! Choosing folders and items: everything, or a ticked part of the tree.

use std::collections::BTreeSet;

use gpui::{
    AnyElement, Context, IntoElement, ParentElement, Styled, div, prelude::*, uniform_list,
};
use gpui_component::Disableable as _;
use gpui_component::checkbox::Checkbox;
use sqlly_ssrs::model::{CatalogItem, ItemKind, is_under, path_key};

use super::{ReportServersView, hint, rows, s};
use crate::localization::{count, format as tf, text as t};
use crate::segmented::segmented_control;
use crate::theme::Theme;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Scope {
    /// Only what is ticked, instead of everything.
    pub some: bool,
    ticked: BTreeSet<String>,
}

impl Scope {
    /// Paths for the engine, where an empty list means everything.
    pub fn paths(&self) -> Vec<String> {
        if self.some {
            self.ticked.iter().cloned().collect()
        } else {
            Vec::new()
        }
    }

    pub fn is_empty(&self) -> bool {
        self.some && self.ticked.is_empty()
    }

    pub fn len(&self) -> usize {
        self.ticked.len()
    }

    pub fn has(&self, path: &str) -> bool {
        self.ticked.iter().any(|t| is_under(path, t))
    }

    /// Ticked through a folder above it, so it cannot be left out by itself.
    pub fn through_parent(&self, path: &str) -> bool {
        self.ticked
            .iter()
            .any(|t| path_key(t) != path_key(path) && is_under(path, t))
    }

    pub fn set(&mut self, path: &str, on: bool) {
        // A folder stands for everything in it.
        self.ticked.retain(|t| !is_under(t, path));
        if on {
            self.ticked.insert(path.to_owned());
        }
    }
}

/// Folders before what is in them, siblings by name.
pub fn sort_as_tree(items: &mut [CatalogItem]) {
    // `/` sorts below every character a name can hold in this key, so a
    // folder's items stay together.
    items.sort_by_cached_key(|i| path_key(&i.path).replace('/', "\u{0}"));
}

impl ReportServersView {
    pub(super) fn render_scope(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(opened) = self.opened.clone() else {
            return div().into_any_element();
        };
        let view = cx.entity();
        let choice = segmented_control(
            "report-scope",
            [
                (false, t("report_servers.scope.everything")),
                (true, t("report_servers.scope.chosen")),
            ],
            self.scope.some,
            move |some, _, app| {
                view.update(app, |this, cx| {
                    this.scope.some = some;
                    cx.notify();
                });
            },
        );
        let head = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(s(10.0))
            .child(choice)
            .when(self.scope.some, |head| {
                head.child(hint(tf(
                    "report_servers.scope.count",
                    &[("count", count(self.scope.len()))],
                )))
            });
        let list = self.scope.some.then(|| {
            let total = opened.inventory.items.len();
            uniform_list(
                "report-scope-tree",
                total,
                cx.processor(
                    move |this: &mut Self, range: std::ops::Range<usize>, _, cx| {
                        let Some(opened) = this.opened.clone() else {
                            return Vec::new();
                        };
                        let items = &opened.inventory.items;
                        range
                            .filter_map(|ix| items.get(ix).map(|item| (ix, item)))
                            .map(|(ix, item)| {
                                let path = item.path.clone();
                                let depth = path.matches('/').count().saturating_sub(1);
                                div()
                                    .h(gpui::px(Theme::row_height()))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(s(8.0))
                                    .pl(s(8.0 + 18.0 * depth as f32))
                                    .whitespace_nowrap()
                                    .child(
                                        Checkbox::new(("report-scope-item", ix))
                                            .checked(this.scope.has(&path))
                                            .disabled(this.scope.through_parent(&path))
                                            .label(item.name().to_owned())
                                            .on_click(cx.listener(
                                                move |this, on: &bool, _, cx| {
                                                    this.scope.set(&path, *on);
                                                    cx.notify();
                                                },
                                            )),
                                    )
                                    .when(item.kind != ItemKind::Folder, |row| {
                                        row.child(
                                            div()
                                                .text_color(Theme::text_dim())
                                                .text_sm()
                                                .child(rows::kind(item.kind)),
                                        )
                                    })
                            })
                            .collect()
                    },
                ),
            )
            .h(s(220.0))
            .border_1()
            .border_color(Theme::border())
            .rounded(s(4.0))
        });
        div()
            .flex()
            .flex_col()
            .gap(s(6.0))
            .child(head)
            .children(list)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_stands_for_what_is_in_it() {
        let mut scope = Scope::default();
        assert!(scope.paths().is_empty() && !scope.is_empty(), "everything");
        scope.some = true;
        assert!(scope.is_empty());
        scope.set("/Sales/Daily", true);
        scope.set("/Sales", true);
        assert_eq!(scope.paths(), ["/Sales"]);
        assert!(scope.has("/Sales/Daily") && scope.through_parent("/Sales/Daily"));
        assert!(!scope.through_parent("/Sales") && !scope.has("/SalesOld"));
        scope.set("/Sales", false);
        assert!(scope.is_empty());
    }

    #[test]
    fn the_tree_keeps_folders_with_their_items() {
        let mut items: Vec<CatalogItem> = ["/Sales/B", "/Sales-2023", "/Sales", "/a", "/Sales/a"]
            .map(|p| CatalogItem::new(p, ItemKind::Report))
            .to_vec();
        sort_as_tree(&mut items);
        let order: Vec<&str> = items.iter().map(|i| i.path.as_str()).collect();
        assert_eq!(
            order,
            ["/a", "/Sales", "/Sales/a", "/Sales/B", "/Sales-2023"]
        );
    }
}
