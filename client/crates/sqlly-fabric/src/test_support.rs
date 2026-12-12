//! Scripted transport and sleeper shared by the crate's tests.

use std::cell::RefCell;
use std::collections::VecDeque;

use crate::rest::{FabricTransport, HttpReply, HttpRequest, Sleeper};

/// Answers requests from a script and records what was sent.
///
/// A request whose URL contains a [`FakeTransport::route`] key is answered
/// from that route (its last reply repeats); otherwise from the queue given
/// to [`FakeTransport::new`], in order; otherwise with the
/// [`FakeTransport::always`] reply. With none of them it is a network error.
#[derive(Default)]
pub(crate) struct FakeTransport {
    pub(crate) replies: RefCell<VecDeque<Result<HttpReply, String>>>,
    pub(crate) routes: RefCell<Vec<(String, VecDeque<HttpReply>)>>,
    pub(crate) fallback: Option<HttpReply>,
    /// Every request with the bearer it was sent with.
    pub(crate) sent: RefCell<Vec<(HttpRequest, String)>>,
}

impl FakeTransport {
    pub(crate) fn new(replies: Vec<HttpReply>) -> Self {
        Self {
            replies: RefCell::new(replies.into_iter().map(Ok).collect()),
            ..Default::default()
        }
    }

    /// Answers every request with `reply`.
    pub(crate) fn always(reply: HttpReply) -> Self {
        Self {
            fallback: Some(reply),
            ..Default::default()
        }
    }

    /// Answers requests whose URL contains `url_part` with `replies`, in
    /// order; the last one repeats.
    pub(crate) fn route(&self, url_part: &str, replies: Vec<HttpReply>) {
        self.routes
            .borrow_mut()
            .push((url_part.to_string(), replies.into()));
    }

    pub(crate) fn urls(&self) -> Vec<String> {
        self.sent
            .borrow()
            .iter()
            .map(|(r, _)| r.url.clone())
            .collect()
    }

    pub(crate) fn requests(&self) -> Vec<HttpRequest> {
        self.sent.borrow().iter().map(|(r, _)| r.clone()).collect()
    }
}

#[async_trait::async_trait(?Send)]
impl FabricTransport for FakeTransport {
    async fn send(&self, req: &HttpRequest, bearer: &str) -> Result<HttpReply, String> {
        self.sent
            .borrow_mut()
            .push((req.clone(), bearer.to_string()));
        if let Some((_, list)) = self
            .routes
            .borrow_mut()
            .iter_mut()
            .find(|(part, _)| req.url.contains(part.as_str()))
        {
            return if list.len() > 1 {
                list.pop_front().ok_or_else(|| "empty route".to_string())
            } else {
                list.front()
                    .cloned()
                    .ok_or_else(|| "empty route".to_string())
            };
        }
        if let Some(reply) = self.replies.borrow_mut().pop_front() {
            return reply;
        }
        self.fallback
            .clone()
            .ok_or_else(|| "no scripted reply".to_string())
    }
}

/// Records each wait instead of sleeping.
#[derive(Default)]
pub(crate) struct FakeSleeper {
    pub(crate) slept: RefCell<Vec<u64>>,
}

#[async_trait::async_trait(?Send)]
impl Sleeper for FakeSleeper {
    async fn sleep_secs(&self, secs: u64) {
        self.slept.borrow_mut().push(secs);
    }
}

/// A sleeper for tests that do not look at the waits.
pub(crate) struct NoSleep;

#[async_trait::async_trait(?Send)]
impl Sleeper for NoSleep {
    async fn sleep_secs(&self, _secs: u64) {}
}

pub(crate) fn run<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(f)
}

pub(crate) fn reply(status: u16, body: &str) -> HttpReply {
    reply_h(status, &[], body)
}

pub(crate) fn reply_h(status: u16, headers: &[(&str, &str)], body: &str) -> HttpReply {
    HttpReply {
        status,
        headers: headers
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        body: body.to_string(),
    }
}
