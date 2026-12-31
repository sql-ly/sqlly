//! OneLake operations: mirroring health and limits, file browsing, storage
//! and tier costs, shortcuts, table metadata and retention.
//!
//! Everything here reads. Calls that need the Fabric token go through
//! [`crate::rest::FabricClient`]; calls that need the storage token go
//! through [`storage_get`], which sends it to one exact host only.

pub mod blob;
pub mod browse;
pub mod mirror_limits;
pub mod mirroring;
pub mod report;
pub mod retention;
pub mod sample;
pub mod shortcuts;
pub mod storage;
pub mod tables_api;
pub mod tiers;

use crate::onelake::{BinaryReply, OneLakeTransport};
use crate::rest::{ApiError, HttpReply, classify, https_authority};

/// A file, folder, table or column name as it may be put on screen or in a
/// terminal: control characters (escape sequences, line breaks) and
/// characters that reorder or hide text are replaced, so a name chosen by
/// someone else cannot look like a different one.
pub fn shown_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            let hidden = c.is_control()
                || matches!(c,
                    '\u{061C}'
                    | '\u{200B}'..='\u{200F}'
                    | '\u{2028}'..='\u{202E}'
                    | '\u{2060}'..='\u{2069}'
                    | '\u{FEFF}'
                    | '\u{E000}'..='\u{E001}');
            if hidden { '\u{FFFD}' } else { c }
        })
        .collect()
}

/// One GET with the storage token, sent only when `url` is https on exactly
/// `host`. A body over `max_bytes` is an error, never a shortened answer.
pub(crate) async fn storage_get<T: OneLakeTransport + ?Sized>(
    transport: &T,
    token: &str,
    host: &str,
    url: &str,
    max_bytes: u64,
) -> Result<BinaryReply, ApiError> {
    if !https_authority(url).is_some_and(|(h, _)| h.eq_ignore_ascii_case(host)) {
        return Err(ApiError::UntrustedUrl(url.to_string()));
    }
    let reply = transport
        .get_capped(url, token, None, max_bytes.saturating_add(1))
        .await
        .map_err(|e| {
            ApiError::Transport(if token.is_empty() {
                e
            } else {
                e.replace(token, "***")
            })
        })?;
    if !(200..300).contains(&reply.status) {
        classify(&error_reply(&reply))?;
    }
    if reply.body.len() as u64 > max_bytes {
        return Err(ApiError::InvalidResponse(format!(
            "the OneLake reply is over the {max_bytes} byte limit"
        )));
    }
    Ok(reply)
}

/// The Blob service answers errors in XML, with the code in a header.
/// [`classify`] reads JSON, so the XML's code and message are handed over in
/// that shape.
fn error_reply(reply: &BinaryReply) -> HttpReply {
    let text = String::from_utf8_lossy(&reply.body).into_owned();
    let between = |open: &str, close: &str| {
        let start = text.find(open)? + open.len();
        let end = text[start..].find(close)?;
        Some(text[start..start + end].trim().to_string())
    };
    let body = if serde_json::from_str::<serde_json::Value>(&text).is_ok() {
        text
    } else {
        let code = reply
            .header("x-ms-error-code")
            .map(str::to_string)
            .or_else(|| between("<Code>", "</Code>"));
        let message = between("<Message>", "</Message>").or_else(|| code.clone());
        serde_json::json!({ "errorCode": code, "message": message }).to_string()
    };
    HttpReply {
        status: reply.status,
        headers: reply.headers.clone(),
        body,
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use std::cell::RefCell;
    use std::collections::VecDeque;

    use crate::onelake::{BinaryReply, OneLakeTransport};

    /// Answers storage GETs from a list, in order, and records the URLs.
    pub(crate) struct FakeStorage {
        replies: RefCell<VecDeque<Result<BinaryReply, String>>>,
        pub(crate) urls: RefCell<Vec<String>>,
    }

    impl FakeStorage {
        pub(crate) fn new(replies: Vec<Result<BinaryReply, String>>) -> Self {
            Self {
                replies: RefCell::new(replies.into()),
                urls: RefCell::default(),
            }
        }
    }

    #[async_trait::async_trait(?Send)]
    impl OneLakeTransport for FakeStorage {
        async fn get(
            &self,
            url: &str,
            _bearer: &str,
            _range: Option<(u64, u64)>,
        ) -> Result<BinaryReply, String> {
            self.urls.borrow_mut().push(url.to_string());
            self.replies
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| Err("no scripted reply".into()))
        }
    }

    pub(crate) fn ok(body: &str) -> Result<BinaryReply, String> {
        with_status(200, &[], body)
    }

    pub(crate) fn with_status(
        status: u16,
        headers: &[(&str, &str)],
        body: &str,
    ) -> Result<BinaryReply, String> {
        Ok(BinaryReply {
            status,
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: body.as_bytes().to_vec(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{FakeStorage, ok, with_status};
    use super::*;
    use crate::test_support::run;

    #[test]
    fn a_name_cannot_carry_escapes_or_reordered_text() {
        assert_eq!(shown_name("orders 2026.csv"), "orders 2026.csv");
        assert_eq!(shown_name("\u{1b}[2Jx"), "\u{FFFD}[2Jx");
        assert_eq!(shown_name("inv\u{202E}fdp.exe"), "inv\u{FFFD}fdp.exe");
        assert_eq!(shown_name("a\r\nb"), "a\u{FFFD}\u{FFFD}b");
        assert_eq!(shown_name("注文"), "注文");
    }

    #[test]
    fn the_storage_token_goes_to_one_host_only() {
        for bad in [
            "https://evil.example/x",
            "http://onelake.blob.fabric.microsoft.com/x",
            "https://onelake.blob.fabric.microsoft.com@evil.example/x",
            "https://onelake.blob.fabric.microsoft.com.evil.example/x",
        ] {
            let t = FakeStorage::new(vec![ok("")]);
            let got = run(storage_get(&t, "tok", blob::ONELAKE_BLOB_HOST, bad, 10));
            assert!(matches!(got, Err(ApiError::UntrustedUrl(_))), "{bad}");
            assert!(t.urls.borrow().is_empty(), "{bad}");
        }
    }

    #[test]
    fn a_transport_error_never_shows_the_token_and_xml_errors_are_named() {
        let url = "https://onelake.blob.fabric.microsoft.com/w";
        let host = blob::ONELAKE_BLOB_HOST;
        let t = FakeStorage::new(vec![Err("sent secret-token".into())]);
        assert_eq!(
            run(storage_get(&t, "secret-token", host, url, 10)),
            Err(ApiError::Transport("sent ***".into()))
        );
        let t = FakeStorage::new(vec![with_status(
            403,
            &[("x-ms-error-code", "AuthorizationFailure")],
            "<?xml version=\"1.0\"?><Error><Code>AuthorizationFailure</Code><Message>No access.</Message></Error>",
        )]);
        assert_eq!(
            run(storage_get(&t, "t", host, url, 10)),
            Err(ApiError::Forbidden {
                message: "No access.".into(),
                request_id: None
            })
        );
        let t = FakeStorage::new(vec![ok("12345678901")]);
        assert!(run(storage_get(&t, "t", host, url, 10)).is_err());
    }
}
