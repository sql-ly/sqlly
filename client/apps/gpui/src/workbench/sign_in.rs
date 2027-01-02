//! Sign-ins that expire, renewed before a page uses its connection. The app
//! renews them the way it does for a query run; a page only waits for it.

use std::cell::RefCell;
use std::rc::Rc;

use gpui::{App, AsyncApp};
use sqlly_core::{AuthenticationType, ConnectionProfile};
use sqlly_services::tool_read::ReadError;
use tokio::sync::oneshot;

use super::{WorkbenchContext, WorkbenchEvent};

/// The connection with its new sign-in, or why there is none.
pub type Answer = Result<Box<ConnectionProfile>, String>;

/// A page asks the app to renew the sign-in of a connection.
#[derive(Clone)]
pub struct SignIn {
    pub profile: Box<ConnectionProfile>,
    /// Whether a browser window may open for it. Not for a read that starts
    /// by itself: nobody may be there to answer.
    pub may_ask: bool,
    answer: Rc<RefCell<Option<oneshot::Sender<Answer>>>>,
}

impl SignIn {
    pub fn new(profile: ConnectionProfile, may_ask: bool) -> (Self, oneshot::Receiver<Answer>) {
        let (answer, answered) = oneshot::channel();
        let request = Self {
            profile: Box::new(profile),
            may_ask,
            answer: Rc::new(RefCell::new(Some(answer))),
        };
        (request, answered)
    }

    /// Where the answer goes. `None` once somebody took it.
    pub fn take_answer(&self) -> Option<oneshot::Sender<Answer>> {
        self.answer.borrow_mut().take()
    }
}

impl std::fmt::Debug for SignIn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignIn")
            .field("connection", &self.profile.id)
            .field("may_ask", &self.may_ask)
            .finish_non_exhaustive()
    }
}

/// Whether the app has to look at this sign-in before each use. Every other
/// connection opens with what is saved for it.
pub fn can_expire(profile: &ConnectionProfile) -> bool {
    let how = &profile.authentication;
    how.is_pg_oauth_device_flow()
        || how.is_warehouse()
        || profile.needs_cloud_iam_token()
        || profile.entra_account.is_some()
            && matches!(
                how,
                AuthenticationType::EntraBrowser | AuthenticationType::EntraDeviceCode
            )
}

impl WorkbenchContext {
    fn sign_in(
        &self,
        profile: &ConnectionProfile,
        may_ask: bool,
        cx: &mut App,
    ) -> oneshot::Receiver<Answer> {
        let (request, answered) = SignIn::new(profile.clone(), may_ask);
        (self.emit)(WorkbenchEvent::SignIn(request), cx);
        answered
    }
}

/// `profiles` with sign-ins that work now. One after the other: of two
/// sign-in windows, one would hide the other.
pub async fn renewed<const N: usize>(
    ctx: &WorkbenchContext,
    mut profiles: [ConnectionProfile; N],
    may_ask: bool,
    cx: &AsyncApp,
) -> Result<[ConnectionProfile; N], ReadError> {
    for profile in &mut profiles {
        if !can_expire(profile) {
            continue;
        }
        let answered = cx.update(|cx| ctx.sign_in(profile, may_ask, cx));
        *profile = match answered.await {
            Ok(Ok(signed)) => *signed,
            Ok(Err(why)) => return Err(ReadError::Failed(why)),
            // The tab or its window is gone.
            Err(_) => return Err(ReadError::Cancelled),
        };
    }
    Ok(profiles)
}
