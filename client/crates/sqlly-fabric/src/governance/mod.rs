//! Permissions, labels, tenant settings and SQL audit logs.
//!
//! Everything here is a read. Each source can fail on its own, and a source
//! that was not read is reported as a gap next to what was found, never as
//! "nobody" or "nothing".

pub mod audit;
pub mod error_map;
pub mod export;
pub mod labels;
pub mod restrictions;
pub mod sample;
pub mod security;
pub mod sql_grants;
pub mod tenant;

use crate::access::AccessFailure;
use crate::rest::{
    ApiError, FabricClient, FabricTransport, HttpReply, Method, Page, Sleeper, classify,
    encode_path_segment,
};
use error_map::ServiceError;

/// The first result set of a query, as text. Column names are matched
/// without regard to case.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RowSet {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
}

impl RowSet {
    /// Position of a column, or an error naming it: a reply without an
    /// expected column is not read as an empty answer.
    pub(crate) fn column(&self, name: &str) -> Result<usize, String> {
        self.columns
            .iter()
            .position(|c| c.eq_ignore_ascii_case(name))
            .ok_or_else(|| format!("the reply has no {name} column"))
    }
}

pub(crate) fn cell(row: &[Option<String>], ix: usize) -> Option<&str> {
    row.get(ix)
        .and_then(|v| v.as_deref())
        .map(str::trim)
        .filter(|v| !v.is_empty())
}

pub(crate) fn flag(value: Option<&str>) -> bool {
    value.is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

/// A failed read that keeps the service's own error code. [`ApiError`]
/// drops the code of a 401, 403 or 404, and the code is what tells a
/// missing role from a tenant setting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallFailure {
    pub error: ApiError,
    pub service: Box<ServiceError>,
}

impl CallFailure {
    /// The shape the access views explain, with the service code when there
    /// is one.
    pub fn access_failure(&self) -> AccessFailure {
        let mut failure = AccessFailure::from(&self.error);
        if let Some(code) = &self.service.code {
            failure.code = Some(match self.service.status {
                Some(status) => format!("HTTP {status} {code}"),
                None => code.clone(),
            });
        }
        failure
    }

    fn local(error: ApiError, url: &str) -> Self {
        Self {
            service: Box::new(ServiceError {
                status: None,
                code: None,
                message: error.to_string(),
                request_id: error.request_id().map(str::to_string),
                url: Some(url.to_string()),
            }),
            error,
        }
    }
}

/// A listing read page by page; `complete` is false when it stopped early.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pages<T> {
    pub items: Vec<T>,
    pub complete: bool,
}

impl<T: FabricTransport + ?Sized, S: Sleeper + ?Sized> FabricClient<'_, T, S> {
    /// One GET, waiting out throttling like the other reads.
    pub(crate) async fn get_explained(&self, url: &str) -> Result<HttpReply, CallFailure> {
        let mut tries = 0;
        loop {
            let reply = self
                .send_with(Method::Get, url, None)
                .await
                .map_err(|e| CallFailure::local(e, url))?;
            match classify(&reply) {
                Ok(()) => return Ok(reply),
                Err(ApiError::Throttled {
                    retry_after_secs, ..
                }) if tries < self.limits.max_throttle_retries => {
                    tries += 1;
                    self.sleeper
                        .sleep_secs(self.throttle_wait(retry_after_secs))
                        .await;
                }
                Err(error) => {
                    return Err(CallFailure {
                        error,
                        service: Box::new(ServiceError::from_reply(&reply, url)),
                    });
                }
            }
        }
    }

    /// Follows continuation tokens on this client's own host only.
    pub(crate) async fn list_explained<U>(
        &self,
        first_url: String,
        parse: impl Fn(&str) -> Result<Page<U>, ApiError>,
    ) -> Result<Pages<U>, CallFailure> {
        let mut items = Vec::new();
        let mut url = first_url.clone();
        for _ in 0..self.limits.max_pages {
            let reply = self.get_explained(&url).await?;
            let page = parse(&reply.body).map_err(|e| CallFailure::local(e, &url))?;
            items.extend(page.items);
            url = match (page.continuation_token, page.continuation_uri) {
                (Some(token), _) => {
                    let sep = if first_url.contains('?') { '&' } else { '?' };
                    format!(
                        "{first_url}{sep}continuationToken={}",
                        encode_path_segment(&token)
                    )
                }
                (None, Some(uri)) if self.is_own_url(&uri) => uri,
                (None, Some(uri)) => {
                    return Err(CallFailure::local(ApiError::UntrustedUrl(uri), &first_url));
                }
                (None, None) => {
                    return Ok(Pages {
                        items,
                        complete: true,
                    });
                }
            };
        }
        Ok(Pages {
            items,
            complete: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{FakeTransport, NoSleep, reply, run};

    #[test]
    fn a_refused_read_keeps_the_service_code() {
        let transport = FakeTransport::always(reply(
            403,
            r#"{"errorCode":"InsufficientPrivileges","message":"no","requestId":"r-1"}"#,
        ));
        let client = FabricClient::new(&transport, &NoSleep, "t");
        let failure =
            run(client.get_explained("https://api.fabric.microsoft.com/v1/admin/domains"))
                .expect_err("refused");
        assert_eq!(
            failure.service.code.as_deref(),
            Some("InsufficientPrivileges")
        );
        let shown = failure.access_failure();
        assert_eq!(
            shown.code.as_deref(),
            Some("HTTP 403 InsufficientPrivileges")
        );
        assert_eq!(shown.request_id.as_deref(), Some("r-1"));
    }

    #[test]
    fn paging_never_follows_another_host() {
        let transport = FakeTransport::always(reply(
            200,
            r#"{"value":[],"continuationUri":"https://evil.example/next"}"#,
        ));
        let client = FabricClient::new(&transport, &NoSleep, "t");
        let out = run(client.list_explained(
            "https://api.fabric.microsoft.com/v1/x".to_string(),
            |body| crate::rest::parse_page(body, |_| Ok(())),
        ));
        assert!(matches!(
            out,
            Err(CallFailure {
                error: ApiError::UntrustedUrl(_),
                ..
            })
        ));
        assert_eq!(transport.urls().len(), 1);
    }
}
