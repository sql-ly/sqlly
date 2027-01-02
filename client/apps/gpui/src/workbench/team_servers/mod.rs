//! Team servers: sign in to one through the browser and open the shared
//! connections a person was given, without their passwords ever being here.

#[cfg(not(target_arch = "wasm32"))]
mod servers;
#[cfg(not(target_arch = "wasm32"))]
mod view;

use gpui::{AnyView, App, Window};

use super::WorkbenchContext;

#[cfg(not(target_arch = "wasm32"))]
pub fn build(ctx: WorkbenchContext, window: &mut Window, cx: &mut App) -> AnyView {
    view::build(ctx, window, cx)
}

/// The browser app is itself served by a team server or has no servers at
/// all, so there is nothing to sign in to from it.
#[cfg(target_arch = "wasm32")]
pub fn build(_: WorkbenchContext, _: &mut Window, cx: &mut App) -> AnyView {
    use gpui::prelude::*;
    use gpui::{Context, Render};

    struct DesktopOnly;
    impl Render for DesktopOnly {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            super::kit::page(
                "workbench-team-servers",
                crate::localization::text("workbench.team_servers.tab_title"),
                crate::localization::text("workbench.team_servers.desktop_only"),
            )
        }
    }
    cx.new(|_| DesktopOnly).into()
}
