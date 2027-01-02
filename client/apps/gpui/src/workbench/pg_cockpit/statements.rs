//! pg_stat_statements: whether it is on, and the way to the ranking.

use gpui::prelude::*;
use gpui::{Context, Render, Window};
use gpui_component::Disableable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use sqlly_services::pg_cockpit::extensions::install_script;

use super::super::Surface;
use super::{Target, ui};
use crate::localization;

const NAME: &str = "pg_stat_statements";

pub(super) struct StatementsPane {
    target: Target,
}

impl StatementsPane {
    pub fn new(target: Target) -> Self {
        Self { target }
    }
}

impl Render for StatementsPane {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let installed = self.target.installed(NAME).is_some();
        let available = self.target.extensions.iter().any(|e| e.name == NAME);
        let loaded = self.target.env.preloads(NAME);
        let state = match (installed, loaded) {
            (_, Some(false)) => ui::warning(localization::text(
                "workbench.pg_cockpit.statements.not_loaded",
            )),
            (true, Some(true)) => {
                ui::note(localization::text("workbench.pg_cockpit.statements.on"))
            }
            (true, None) => ui::note(localization::text(
                "workbench.pg_cockpit.statements.load_unknown",
            )),
            (false, _) if available => ui::warning(localization::text(
                "workbench.pg_cockpit.statements.not_installed",
            )),
            (false, _) => ui::warning(localization::text(
                "workbench.pg_cockpit.statements.not_available",
            )),
        };
        ui::column().child(state).child(
            ui::row()
                .children(Surface::Workload.is_released().then(|| {
                    Button::new("pg-cockpit-workload")
                        .primary()
                        .label(localization::text(
                            "workbench.pg_cockpit.statements.open_workload",
                        ))
                        .disabled(!installed)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.target.ctx.open_surface(Surface::Workload, cx);
                        }))
                }))
                .when(!installed && available, |row| {
                    row.child(
                        Button::new("pg-cockpit-install-statements")
                            .label(ui::install_label())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.target.open(NAME.to_string(), install_script(NAME), cx);
                            })),
                    )
                }),
        )
    }
}
