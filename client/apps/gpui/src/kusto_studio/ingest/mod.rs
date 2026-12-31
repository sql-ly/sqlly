//! Getting data into a table: the load wizard, and tools that write the
//! commands for everything it does not send itself.

pub mod forms;
mod load;
mod run;
pub mod tools;

use gpui::prelude::*;
use gpui::{AnyView, App, Context, Window};

use super::{StudioContext, kit};
use crate::localization::text;
use crate::segmented::segmented_control;
use forms::{ScriptTool, Spec};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tab {
    Load,
    Storage,
    Query,
    Mapping,
    ExternalData,
    LightIngest,
    Connection,
}

impl Tab {
    const ALL: [Self; 7] = [
        Self::Load,
        Self::Storage,
        Self::Query,
        Self::Mapping,
        Self::ExternalData,
        Self::LightIngest,
        Self::Connection,
    ];

    /// `None` for the wizard, which is a view of its own.
    fn spec(self, ctx: &StudioContext) -> Option<Spec> {
        Some(match self {
            Self::Load => return None,
            Self::Storage => tools::storage(),
            Self::Query => tools::from_query(),
            Self::Mapping => tools::mapping(),
            Self::ExternalData => tools::external_data(),
            Self::LightIngest => tools::light_ingest(ctx),
            Self::Connection => tools::connection(ctx),
        })
    }
}

struct IngestView {
    ctx: StudioContext,
    tab: Tab,
    /// The wizard stays alive behind the other tabs: it may be sending.
    load: AnyView,
    tool: Option<AnyView>,
}

impl IngestView {
    fn choose(&mut self, tab: Tab, window: &mut Window, cx: &mut Context<Self>) {
        if self.tab == tab {
            return;
        }
        self.tab = tab;
        self.tool = tab.spec(&self.ctx).map(|spec| {
            let ctx = self.ctx.clone();
            cx.new(|cx| ScriptTool::new(ctx, spec, window, cx)).into()
        });
        cx.notify();
    }
}

impl Render for IngestView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        let tabs = Tab::ALL.map(|tab| {
            let label = text(match tab {
                Tab::Load => "kusto_studio.ingest.tab.load_data",
                Tab::Storage => "kusto_studio.ingest.tab.cloud_storage",
                Tab::Query => "kusto_studio.ingest.tab.from_query",
                Tab::Mapping => "kusto_studio.ingest.tab.mappings",
                Tab::ExternalData => "kusto_studio.ingest.tab.external_data",
                Tab::LightIngest => "kusto_studio.ingest.tab.light_ingest",
                Tab::Connection => "kusto_studio.ingest.tab.data_connections",
            });
            (tab, label)
        });
        kit::page(
            "kusto-ingest",
            text("kusto_studio.rail.ingest_item"),
            text("kusto_studio.ingest.page.summary"),
        )
        .child(gpui::div().flex().flex_row().child(segmented_control(
            "kusto-ingest-tabs",
            tabs,
            self.tab,
            move |tab, window, cx| this.update(cx, |this, cx| this.choose(tab, window, cx)),
        )))
        .child(self.tool.clone().unwrap_or_else(|| self.load.clone()))
    }
}

pub fn build(ctx: StudioContext, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| {
        let load = cx
            .new(|cx| load::LoadView::new(ctx.clone(), window, cx))
            .into();
        IngestView {
            ctx,
            tab: Tab::Load,
            load,
            tool: None,
        }
    })
    .into()
}
