//! The extension list and the scripts for the selected one.

use gpui::prelude::*;
use gpui::{Context, Render, Window};
use gpui_component::Disableable as _;
use gpui_component::button::Button;
use sqlly_services::pg_cockpit::extensions::{
    Extension, InstallBlock, install_block, install_script, needs_preload, remove_script,
    update_script,
};

use super::super::kit;
use super::{Target, ui};
use crate::localization;

pub(super) struct ExtensionsPane {
    target: Target,
    grid: ui::Grid,
}

impl ExtensionsPane {
    pub fn new(target: Target, cx: &mut Context<Self>) -> Self {
        let rows = target
            .extensions
            .iter()
            .map(|e| {
                vec![
                    ui::string(e.name.clone()),
                    ui::optional(e.installed.clone()),
                    ui::optional(e.available.clone()),
                    ui::optional(e.schema.clone()),
                    ui::optional(e.about.clone()),
                ]
            })
            .collect();
        let table = ui::table(
            vec![
                ui::name_label(),
                localization::text("workbench.pg_cockpit.extensions.installed"),
                localization::text("workbench.pg_cockpit.extensions.available"),
                localization::text("workbench.pg_cockpit.shared.schema"),
                localization::text("workbench.pg_cockpit.extensions.about"),
            ],
            rows,
        );
        let grid = ui::grid(&table, cx);
        Self { target, grid }
    }

    fn script_button(
        &self,
        id: &'static str,
        label: String,
        enabled: bool,
        extension: &Extension,
        script: fn(&str) -> String,
        cx: &mut Context<Self>,
    ) -> Button {
        let name = extension.name.clone();
        Button::new(id)
            .label(label)
            .disabled(!enabled)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.target.open(name.clone(), script(&name), cx);
            }))
    }
}

impl Render for ExtensionsPane {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let all = &self.target.extensions;
        let updates = all.iter().filter(|e| e.can_update()).count();
        let cards = kit::card_row()
            .child(kit::card(
                localization::text("workbench.pg_cockpit.extensions.installed"),
                localization::count(all.iter().filter(|e| e.installed.is_some()).count()),
                None,
                None,
            ))
            .child(kit::card(
                localization::text("workbench.pg_cockpit.extensions.with_update"),
                localization::count(updates),
                None,
                (updates > 0).then(crate::theme::Theme::warning),
            ));
        let body = ui::column()
            .child(cards)
            .children(ui::grid_view(&self.grid, 320.0));
        let Some(extension) = ui::selected(&self.grid, cx)
            .and_then(|i| all.get(i))
            .cloned()
        else {
            return body.child(ui::note(localization::text(
                "workbench.pg_cockpit.extensions.pick",
            )));
        };
        let block = (extension.installed.is_none())
            .then(|| install_block(&extension.name, &self.target.env))
            .flatten();
        let unsure = extension.installed.is_none()
            && needs_preload(&extension.name)
            && self.target.env.preloads(&extension.name).is_none();
        body.child(ui::heading(extension.name.clone()))
            .children(block.map(|block| {
                ui::warning(match block {
                    InstallBlock::NotPreloaded => localization::format(
                        "workbench.pg_cockpit.extensions.not_preloaded",
                        &[("name", extension.name.as_str())],
                    ),
                    InstallBlock::OtherDatabase => localization::format(
                        "workbench.pg_cockpit.extensions.other_database",
                        &[(
                            "database",
                            self.target.env.cron_database.as_deref().unwrap_or_default(),
                        )],
                    ),
                })
            }))
            .when(unsure, |body| {
                body.child(ui::note(localization::format(
                    "workbench.pg_cockpit.extensions.preload_unknown",
                    &[("name", extension.name.as_str())],
                )))
            })
            .child(
                ui::row()
                    .child(self.script_button(
                        "pg-cockpit-install",
                        ui::install_label(),
                        extension.installed.is_none() && block.is_none(),
                        &extension,
                        install_script,
                        cx,
                    ))
                    .child(self.script_button(
                        "pg-cockpit-update",
                        localization::text("workbench.pg_cockpit.extensions.update"),
                        extension.can_update(),
                        &extension,
                        update_script,
                        cx,
                    ))
                    .child(self.script_button(
                        "pg-cockpit-remove",
                        localization::text("workbench.pg_cockpit.extensions.remove"),
                        extension.installed.is_some(),
                        &extension,
                        remove_script,
                        cx,
                    )),
            )
            .child(ui::note(localization::text(
                "workbench.pg_cockpit.shared.opens_script",
            )))
    }
}
