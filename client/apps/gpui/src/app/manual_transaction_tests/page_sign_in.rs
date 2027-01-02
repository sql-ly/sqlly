//! Tool pages whose connection has to sign in again before they use it.

use sqlly_core::{AuthenticationType, EntraAccountBinding};
use sqlly_services::tool_read::ReadError;
use tokio_util::sync::CancellationToken;

use super::late_sign_in::{EXPIRED, end_sign_in, waiting};
use super::notebook::settle;
use super::*;
use crate::localization::text;
use crate::workbench::kit::{self, CancelOnDrop, How, Load};
use crate::workbench::{Surface, WorkbenchContext, WorkbenchView};

type Sent = Arc<Mutex<Vec<&'static str>>>;

/// A page with one job, which only notes that it was sent.
struct Page {
    name: &'static str,
    load: Load<()>,
    guard: Option<CancelOnDrop>,
}

pub(super) fn signs_in_with_entra(profile: &mut ConnectionProfile) {
    profile.authentication = AuthenticationType::EntraBrowser;
    profile.entra_account = Some(EntraAccountBinding {
        account_id: "account:tenant".into(),
        tenant_id: "tenant".into(),
        username: None,
    });
}

struct Pages<'a> {
    tab: Tab<'a>,
    ctx: WorkbenchContext,
    profile: ConnectionProfile,
    sent: Sent,
    _view: gpui::Entity<WorkbenchView>,
    _files: SessionFileGuard,
}

impl<'a> Pages<'a> {
    fn open(cx: &'a mut TestAppContext) -> Self {
        let files = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
        let mut tab = Tab::open(cx);
        let mut profile = tab.profile.clone();
        signs_in_with_entra(&mut profile);
        let asked = profile.clone();
        let (view, ctx) = tab.with(|app, cx| {
            app.late_sign_ins = Some(Vec::new());
            app.set_status(
                StatusLevel::Info,
                text("workbench.schema_design.status.compared"),
            );
            let router = app.service_router.clone();
            let view = cx.new(|cx| WorkbenchView::new(Surface::Workload, Some(asked), router, cx));
            cx.subscribe(&view, AppView::handle_workbench_event)
                .detach();
            let ctx = view.read(cx).context();
            (view, ctx)
        });
        Self {
            tab,
            ctx,
            profile,
            sent: Sent::default(),
            _view: view,
            _files: files,
        }
    }

    fn start(&mut self, name: &'static str, stop: Option<CancellationToken>) -> gpui::Entity<Page> {
        let (ctx, profile, sent) = (self.ctx.clone(), self.profile.clone(), self.sent.clone());
        let page = self.tab.with(|_, cx| {
            cx.new(|cx| {
                let how = How {
                    stop,
                    ..How::default()
                };
                let guard = kit::run_signed_with(
                    &ctx,
                    [profile],
                    how,
                    cx,
                    move |_, _| async move {
                        sent.lock().unwrap().push(name);
                        Ok(())
                    },
                    |page: &mut Page, result, _| {
                        page.load = match result {
                            Ok(()) => Load::Ready(()),
                            Err(error) => Load::Error(error),
                        }
                    },
                );
                Page {
                    name,
                    load: Load::Loading,
                    guard: Some(guard),
                }
            })
        });
        self.tab.cx.run_until_parked();
        assert_eq!(self.sent(), [] as [&str; 0], "{name} waits for its sign-in");
        page
    }

    fn sent(&self) -> Vec<&'static str> {
        let mut sent = self.sent.lock().unwrap().clone();
        sent.sort_unstable();
        sent
    }

    fn shows(&mut self, page: &gpui::Entity<Page>) -> Load<()> {
        self.tab.with(|_, cx| page.read(cx).load.clone())
    }
}

#[gpui::test]
fn pages_share_one_sign_in_and_each_sends_once(cx: &mut TestAppContext) {
    let mut pages = Pages::open(cx);
    let (one, two) = (pages.start("one", None), pages.start("two", None));
    assert_eq!(waiting(&mut pages.tab), 1);
    assert_eq!(pages.tab.status(), "Signing in");

    end_sign_in(&mut pages.tab, None);
    assert_eq!(pages.sent(), ["one", "two"]);
    let before = text("workbench.schema_design.status.compared");
    assert_eq!(pages.tab.status(), before, "the line is as it was");
    for page in [one, two] {
        let shown = pages.shows(&page);
        assert!(matches!(shown, Load::Ready(())), "{shown:?}");
    }
    assert_eq!(waiting(&mut pages.tab), 0, "nobody asks a second time");
}

#[gpui::test]
fn a_page_closed_during_its_sign_in_sends_nothing(cx: &mut TestAppContext) {
    let mut pages = Pages::open(cx);
    let (closed, open) = (pages.start("closed", None), pages.start("open", None));
    pages.tab.with(|_, cx| {
        closed.update(cx, |page, _| {
            assert_eq!(page.name, "closed");
            page.guard = None;
        })
    });
    end_sign_in(&mut pages.tab, None);
    assert_eq!(pages.sent(), ["open"]);
    assert!(pages.shows(&closed).is_loading(), "nobody told it anything");
    assert!(!pages.shows(&open).is_loading());
}

#[gpui::test]
fn stop_during_a_sign_in_sends_nothing(cx: &mut TestAppContext) {
    let mut pages = Pages::open(cx);
    let stop = CancellationToken::new();
    let page = pages.start("stopped", Some(stop.clone()));
    stop.cancel();
    settle(&mut pages.tab);
    let shown = pages.shows(&page);
    assert!(
        matches!(shown, Load::Error(ReadError::Cancelled)),
        "at once, not when the sign-in ends: {shown:?}"
    );
    end_sign_in(&mut pages.tab, None);
    assert_eq!(pages.sent(), [] as [&str; 0]);
}

#[gpui::test]
fn a_page_says_why_its_sign_in_failed(cx: &mut TestAppContext) {
    let mut pages = Pages::open(cx);
    let page = pages.start("failed", None);
    end_sign_in(&mut pages.tab, Some(EXPIRED));
    assert_eq!(pages.sent(), [] as [&str; 0]);
    let shown = pages.shows(&page);
    assert!(
        matches!(&shown, Load::Error(ReadError::Failed(why)) if why == EXPIRED),
        "{shown:?}"
    );
}
