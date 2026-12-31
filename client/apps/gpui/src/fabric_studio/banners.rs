//! Lines above every section: what came of a confirmed change whose view
//! was reloaded or switched to another account meanwhile, and alerts found
//! while another section is open.

use super::*;

/// A confirmed change, named the way the user knows it.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SentChange {
    /// The account it was sent with.
    pub account: String,
    /// The workspace's name; `None` for a change outside a workspace.
    pub workspace: Option<String>,
    pub target: String,
}

impl SentChange {
    /// The formatter refuses an argument its message does not use, so
    /// `outcome` is left out while there is none.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    fn text(&self, outcome: Option<&str>) -> String {
        let mut arguments = vec![
            ("account", self.account.as_str()),
            ("target", self.target.as_str()),
        ];
        arguments.extend(self.workspace.as_deref().map(|w| ("workspace", w)));
        arguments.extend(outcome.map(|o| ("outcome", o)));
        let key = match (outcome, &self.workspace) {
            (Some(_), Some(_)) => "fabric_studio.late_change.outcome_workspace",
            (Some(_), None) => "fabric_studio.late_change.outcome",
            (None, Some(_)) => "fabric_studio.late_change.sending_workspace",
            (None, None) => "fabric_studio.late_change.sending",
        };
        tf(key, &arguments)
    }
}

/// A change on its way to Fabric.
#[cfg(not(target_arch = "wasm32"))]
pub(super) struct WriteTask {
    /// The load it was sent in.
    generation: u64,
    change: SentChange,
    _task: gpui::Task<()>,
}

#[cfg(not(target_arch = "wasm32"))]
impl WriteTask {
    pub(super) fn new(generation: u64, change: SentChange, task: gpui::Task<()>) -> Self {
        Self {
            generation,
            change,
            _task: task,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BannerKind {
    /// Kept across loads and accounts, and names both.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    Change,
    /// About the data on show, so it goes with it.
    Alert,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Banner {
    id: usize,
    kind: BannerKind,
    tone: Severity,
    text: String,
}

#[derive(Default)]
pub(super) struct Banners {
    list: Vec<Banner>,
    next: usize,
}

impl Banners {
    fn push(&mut self, kind: BannerKind, tone: Severity, text: String) {
        self.next += 1;
        self.list.push(Banner {
            id: self.next,
            kind,
            tone,
            text,
        });
    }

    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(super) fn push_change(&mut self, change: &SentChange, tone: Severity, outcome: &str) {
        let text = change.text(Some(outcome));
        self.push(BannerKind::Change, tone, text);
    }

    /// Only the newest alert is shown; DevOps lists them all.
    pub(super) fn push_alert(&mut self, text: String) {
        self.drop_alerts();
        self.push(BannerKind::Alert, Severity::Warning, text);
    }

    pub(super) fn drop_alerts(&mut self) {
        self.list.retain(|b| b.kind != BannerKind::Alert);
    }

    fn dismiss(&mut self, id: usize) {
        self.list.retain(|b| b.id != id);
    }
}

impl FabricStudioView {
    /// Names a change for [`FabricStudioView::send_change`], with the account
    /// the data on show was loaded with.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn sent_change(&self, workspace_id: Option<&str>, target: String) -> SentChange {
        let account = self
            .live_account
            .as_ref()
            .map(|a| a.username.clone().unwrap_or_else(|| a.account_id.clone()))
            .unwrap_or_default();
        let workspace = workspace_id.map(|id| {
            self.state
                .inventory
                .ready()
                .and_then(|inv| inv.workspace(id))
                .map_or_else(|| id.to_string(), |w| w.display_name.clone())
        });
        SentChange {
            account,
            workspace,
            target,
        }
    }

    /// Changes of an earlier load or account that have no answer yet.
    #[cfg(not(target_arch = "wasm32"))]
    fn changes_under_way(&self) -> Vec<String> {
        let mut running: Vec<_> = self
            .write_tasks
            .iter()
            .filter(|(id, w)| w.generation != self.generation && !self.finished_tasks.contains(id))
            .collect();
        running.sort_by_key(|(id, _)| **id);
        running
            .into_iter()
            .map(|(_, w)| w.change.text(None))
            .collect()
    }

    #[cfg(target_arch = "wasm32")]
    fn changes_under_way(&self) -> Vec<String> {
        Vec::new()
    }

    pub(super) fn render_banners(&self, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        let under_way = self.changes_under_way();
        if under_way.is_empty() && self.banners.list.is_empty() {
            return None;
        }
        let line = |mark: Icon, text: String| {
            div()
                .flex()
                .flex_row()
                .items_start()
                .gap(s(8.0))
                .px(s(16.0))
                .py(s(6.0))
                .child(div().flex_none().child(mark))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(Theme::text())
                        .child(text),
                )
        };
        let waiting = under_way
            .into_iter()
            .map(|text| line(icon(AppIcon::Loading, Theme::text_dim()), text));
        let done = self.banners.list.iter().map(|b| {
            let id = b.id;
            let mark = match b.tone {
                Severity::Info => icon(AppIcon::Info, Theme::text_dim()),
                Severity::Warning => glyph(IconName::TriangleAlert, Theme::warning()),
                Severity::Error => glyph(IconName::CircleX, Theme::error()),
            };
            line(mark, b.text.clone()).child(
                Button::new(("fabric-banner-close", id))
                    .xsmall()
                    .ghost()
                    .icon(Icon::empty().path(AppIcon::Close.path()))
                    .tooltip(t("fabric_studio.late_change.dismiss"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.banners.dismiss(id);
                        cx.notify();
                    })),
            )
        });
        Some(
            div()
                .id("fabric-banners")
                .flex_none()
                .max_h(s(160.0))
                .overflow_y_scroll()
                .border_b_1()
                .border_color(Theme::border())
                .bg(Theme::row_hover())
                .children(waiting)
                .children(done),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(workspace: Option<&str>) -> SentChange {
        SentChange {
            account: "ana@larkspur.example".into(),
            workspace: workspace.map(str::to_string),
            target: "Sales WH".into(),
        }
    }

    #[test]
    fn a_late_outcome_names_its_account_and_workspace_and_outlives_a_reload() {
        let mut banners = Banners::default();
        banners.push_alert("late mirror".into());
        banners.push_change(&change(Some("Finance")), Severity::Error, "Refused.");
        // What `next_generation` does on a reload or another account.
        banners.drop_alerts();
        assert_eq!(banners.list.len(), 1);
        for part in ["ana@larkspur.example", "Finance", "Sales WH", "Refused."] {
            assert!(banners.list[0].text.contains(part), "{part}");
        }
        assert_eq!(banners.list[0].tone, Severity::Error);
        let id = banners.list[0].id;
        banners.dismiss(id);
        assert!(banners.list.is_empty());
    }

    #[test]
    fn two_outcomes_are_both_kept_but_only_the_newest_alert() {
        let mut banners = Banners::default();
        banners.push_change(&change(None), Severity::Info, "Done.");
        banners.push_change(&change(None), Severity::Info, "Done.");
        banners.push_alert("first".into());
        banners.push_alert("second".into());
        assert_eq!(banners.list.len(), 3);
        assert_eq!(banners.list[2].text, "second");
    }
}
