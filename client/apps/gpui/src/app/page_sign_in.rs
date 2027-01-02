//! Renews the sign-in of a connection for the tool tabs, in the same way as
//! for a query run.

use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::workbench::sign_in::{Answer, SignIn};

/// The status line, to put back when a page's sign-in is over.
struct StatusLine {
    level: StatusLevel,
    message: String,
    kind: AppStatusKind,
    run_owner: Option<String>,
}

/// A sign-in on its way, and every page that waits for it.
pub(super) struct PageSignIn {
    id: u64,
    profile: ConnectionProfile,
    may_ask: bool,
    waiting: Vec<oneshot::Sender<Answer>>,
}

#[derive(Default)]
pub(super) struct PageSignIns {
    next: u64,
    running: Vec<PageSignIn>,
}

/// What `signed` got for this session, on the profile the page asked with.
/// Everything else stays as the page has it: its database, its policy.
fn stamped(mut asked: ConnectionProfile, signed: &ConnectionProfile) -> ConnectionProfile {
    asked.runtime_entra_access_token = signed.runtime_entra_access_token.clone();
    asked.runtime_cloud_iam_token = signed.runtime_cloud_iam_token.clone();
    asked.runtime_database_user = signed.runtime_database_user.clone();
    asked
}

impl AppView {
    pub(super) fn sign_in_for_page(&mut self, request: &SignIn, cx: &mut Context<Self>) {
        // A page that was closed or stopped meanwhile needs none.
        let Some(answer) = request.take_answer().filter(|answer| !answer.is_closed()) else {
            return;
        };
        let (profile, may_ask) = ((*request.profile).clone(), request.may_ask);
        // The tiles of a board ask at the same moment.
        let same =
            |other: &&mut PageSignIn| other.profile == profile && (other.may_ask || !may_ask);
        if let Some(running) = self.page_sign_ins.running.iter_mut().find(same) {
            running.waiting.push(answer);
            return;
        }
        if let Some(limit) = self.saved_connection_locked(profile.id.0) {
            let reason = crate::license::connection_limit_reason(limit);
            if may_ask {
                self.open_unlock_dialog(Some(reason.clone()), cx);
            }
            let _ = answer.send(Err(reason));
            return;
        }
        let id = self.page_sign_ins.next;
        self.page_sign_ins.next += 1;
        self.page_sign_ins.running.push(PageSignIn {
            id,
            profile: profile.clone(),
            may_ask,
            waiting: vec![answer],
        });
        let before = StatusLine {
            level: self.status_level,
            message: self.status_message.clone(),
            kind: self.status_kind,
            run_owner: self.status_run_owner.clone(),
        };
        // Dropped without a word when the sign-in fails; the reason is then
        // in the status line.
        let (ended, end) = oneshot::channel();
        let then = move |_: &mut Self, signed: ConnectionProfile, _: &mut Context<Self>| {
            let _ = ended.send(signed);
        };
        if may_ask {
            self.with_entra_sql_token(profile, cx, then);
        } else {
            self.with_quiet_sign_in(profile, cx, then);
        }
        let shown = self.status_message.clone();
        cx.spawn(async move |this, cx| {
            let signed = end.await.ok();
            let _ = this.update(cx, |app, cx| {
                app.page_sign_in_ended(id, signed, before, &shown, cx);
            });
        })
        .detach();
    }

    /// Like [`Self::with_entra_sql_token`], but never opens a browser.
    fn with_quiet_sign_in(
        &mut self,
        profile: ConnectionProfile,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, ConnectionProfile, &mut Context<Self>) + 'static,
    ) {
        if crate::warehouse_sign_in::applies(&profile) {
            // The services take the stored sign-in for each run, or say that
            // there is none.
            then(self, profile, cx);
            return;
        }
        if !profile.authentication.is_pg_oauth_device_flow()
            || crate::pg_oauth_token::fresh_access_token(&profile).is_some()
        {
            self.with_entra_sql_token(profile, cx, then);
            return;
        }
        cx.spawn(async move |this, cx| {
            let outcome = crate::pg_oauth_token::ensure_token(
                profile.clone(),
                None,
                CancellationToken::new(),
            )
            .await;
            let _ = this.update(cx, |app, cx| match outcome {
                Ok(token) => app.continue_with_pg_oauth_token(profile, token, cx, then),
                Err(why) => app.set_status(StatusLevel::Error, crate::localization::message(why)),
            });
        })
        .detach();
    }

    fn page_sign_in_ended(
        &mut self,
        id: u64,
        signed: Option<ConnectionProfile>,
        before: StatusLine,
        shown: &str,
        cx: &mut Context<Self>,
    ) {
        let running = &mut self.page_sign_ins.running;
        let Some(at) = running.iter().position(|sign_in| sign_in.id == id) else {
            return;
        };
        let ended = running.remove(at);
        let name = ended.profile.name.clone();
        let answer = match signed {
            Some(signed) => Ok(Box::new(stamped(ended.profile, &signed))),
            None if self.status_level == StatusLevel::Error => Err(self.status_message.clone()),
            None => Err(crate::localization::format(
                "workbench.shared.sign_in_failed",
                &[("name", &name)],
            )),
        };
        // The page shows how it went. The line only told about the wait,
        // unless somebody else wrote there since.
        let own = match &answer {
            Ok(_) => self.status_level == StatusLevel::Busy && self.status_message == shown,
            Err(_) => !ended.may_ask,
        };
        if own {
            self.status_level = before.level;
            self.status_message = before.message;
            self.status_kind = before.kind;
            self.status_run_owner = before.run_owner;
            cx.notify();
        }
        for waiting in ended.waiting {
            let _ = waiting.send(answer.clone());
        }
    }
}
