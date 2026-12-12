//! Read-only OneLake client over the ADLS Gen2 DFS API.
//!
//! OneLake serves each workspace as a filesystem and each item as a
//! directory in it, so a lakehouse table's Delta log lives at
//! `https://onelake.dfs.fabric.microsoft.com/{workspaceId}/{itemId}/Tables/{table}/_delta_log/`
//! (`Tables/{schema}/{table}` in a schema-enabled lakehouse). Only two
//! operations are used, both reads: Path - List (with `x-ms-continuation`
//! paging) and Path - Read (optionally a byte range).
//!
//! Docs:
//! - <https://learn.microsoft.com/en-us/fabric/onelake/onelake-access-api>
//! - <https://learn.microsoft.com/en-us/fabric/onelake/onelake-api-parity>
//! - <https://learn.microsoft.com/en-us/rest/api/storageservices/datalakestoragegen2/path/list>
//! - <https://learn.microsoft.com/en-us/rest/api/storageservices/datalakestoragegen2/path/read>
//!
//! Tokens are for the Azure Storage audience ([`STORAGE_SCOPE`]) and go only
//! to [`is_trusted_onelake_url`] hosts; they are never stored, logged or put
//! in an error.

use chrono::{DateTime, Utc};

use crate::delta_log::{LogEntry, LogListing, LogStore};
use crate::model::ResourceKey;
use crate::rest::{ApiError, HttpReply, classify, encode_path_segment, https_authority};

/// OneLake's global DFS endpoint.
pub const ONELAKE_DFS_HOST: &str = "onelake.dfs.fabric.microsoft.com";
/// Entra scope for OneLake: "OneLake only supports tokens in the Storage
/// audience" (onelake-access-api).
pub const STORAGE_SCOPE: &str = "https://storage.azure.com/.default";
/// DFS REST version sent with every request.
pub const DFS_API_VERSION: &str = "2023-11-03";

/// A reply whose body may be binary (Parquet checkpoints).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BinaryReply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl BinaryReply {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// The reply as text, for status classification and JSON listings.
    fn as_text(&self) -> HttpReply {
        HttpReply {
            status: self.status,
            headers: self.headers.clone(),
            body: String::from_utf8_lossy(&self.body).into_owned(),
        }
    }
}

/// One GET to OneLake. Implementations send `Authorization: Bearer {bearer}`,
/// `x-ms-version: {DFS_API_VERSION}` and, when `range` is set, `Range:
/// bytes={start}-{end}` (inclusive). Never follow redirects. Network failures
/// are `Err(message)`; any HTTP status is `Ok`.
#[async_trait::async_trait(?Send)]
pub trait OneLakeTransport {
    async fn get(
        &self,
        url: &str,
        bearer: &str,
        range: Option<(u64, u64)>,
    ) -> Result<BinaryReply, String>;

    /// [`Self::get`], told the most body bytes the client will use. The
    /// client always calls this one. A transport that reads the body as a
    /// stream should override it and stop at `max_bytes`, so a server that
    /// ignores `Range`, or an unexpectedly large reply, is never held in
    /// memory whole; the default reads everything and leaves the check to
    /// the client. Where a longer reply is an error rather than something
    /// to cut, the client asks for one byte more than its limit, so a body
    /// cut at `max_bytes` is still seen to be too long.
    async fn get_capped(
        &self,
        url: &str,
        bearer: &str,
        range: Option<(u64, u64)>,
        max_bytes: u64,
    ) -> Result<BinaryReply, String> {
        let _ = max_bytes;
        self.get(url, bearer, range).await
    }
}

/// True only for `https://onelake.dfs.fabric.microsoft.com/...`: https, the
/// exact host (any case), no userinfo, default port, no backslashes, spaces
/// or control characters. Checked before the storage token is attached.
pub fn is_trusted_onelake_url(url: &str) -> bool {
    https_authority(url).is_some_and(|(host, _)| host.eq_ignore_ascii_case(ONELAKE_DFS_HOST))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OneLakeLimits {
    /// Pages fetched per directory listing before stopping (5,000 paths a
    /// page).
    pub max_list_pages: usize,
    /// Largest List Paths page accepted, in bytes. A full page of 5,000
    /// paths is a few megabytes.
    pub max_list_bytes: u64,
    /// Largest file accepted when a read asks for the whole file rather
    /// than a prefix.
    pub max_read_bytes: u64,
}

impl Default for OneLakeLimits {
    fn default() -> Self {
        Self {
            max_list_pages: 20,
            max_list_bytes: 32 * 1024 * 1024,
            max_read_bytes: 128 * 1024 * 1024,
        }
    }
}

fn too_long(what: &str, len: usize, limit: u64) -> ApiError {
    ApiError::InvalidResponse(format!(
        "the OneLake {what} is {len} bytes, over the {limit} byte limit"
    ))
}

/// Reads one item's files. Paths passed in are relative to the item root
/// (`Tables/orders/_delta_log`).
pub struct OneLakeClient<'a, T: OneLakeTransport + ?Sized> {
    pub transport: &'a T,
    pub token: &'a str,
    pub item: ResourceKey,
    pub limits: OneLakeLimits,
}

impl<'a, T: OneLakeTransport + ?Sized> OneLakeClient<'a, T> {
    pub fn new(transport: &'a T, token: &'a str, item: ResourceKey) -> Self {
        Self {
            transport,
            token,
            item,
            limits: OneLakeLimits::default(),
        }
    }

    fn filesystem_url(&self) -> String {
        format!(
            "https://{ONELAKE_DFS_HOST}/{}",
            encode_path_segment(&self.item.workspace_id)
        )
    }

    /// `{item}/{path}` with every segment percent-encoded; `..`, `.` and
    /// empty segments are refused so a crafted name cannot leave the item.
    fn item_path(&self, path: &str) -> Result<String, ApiError> {
        let mut out = encode_path_segment(&self.item.item_id);
        for seg in path.split('/').filter(|s| !s.is_empty()) {
            if seg == "." || seg == ".." {
                return Err(ApiError::InvalidResponse(format!(
                    "refused OneLake path with `{seg}`"
                )));
            }
            out.push('/');
            out.push_str(&encode_path_segment(seg));
        }
        Ok(out)
    }

    /// One GET. `max_bytes` is passed to the transport as the most body
    /// bytes wanted; the caller still checks what came back.
    async fn get(
        &self,
        url: &str,
        range: Option<(u64, u64)>,
        max_bytes: u64,
    ) -> Result<BinaryReply, ApiError> {
        if !is_trusted_onelake_url(url) {
            return Err(ApiError::UntrustedUrl(url.to_string()));
        }
        let reply = self
            .transport
            .get_capped(url, self.token, range, max_bytes)
            .await
            .map_err(|e| {
                let msg = if self.token.is_empty() {
                    e
                } else {
                    e.replace(self.token, "***")
                };
                ApiError::Transport(msg)
            })?;
        // Only an error body is read as text; a file's bytes are not copied.
        if !(200..300).contains(&reply.status) {
            classify(&reply.as_text())?;
        }
        Ok(reply)
    }

    /// The URL of the first List Paths page for `dir` (non-recursive).
    pub fn list_url(&self, dir: &str) -> Result<String, ApiError> {
        Ok(format!(
            "{}?resource=filesystem&recursive=false&directory={}",
            self.filesystem_url(),
            self.item_path(dir)?
        ))
    }

    /// The Path - Read URL of `path`.
    pub fn read_url(&self, path: &str) -> Result<String, ApiError> {
        Ok(format!(
            "{}/{}",
            self.filesystem_url(),
            self.item_path(path)?
        ))
    }

    /// Lists `dir`'s direct children, following `x-ms-continuation` up to
    /// `max_list_pages`. Names come back relative to the item root.
    pub async fn list_dir(&self, dir: &str) -> Result<LogListing, ApiError> {
        let first = self.list_url(dir)?;
        let item_prefix = format!("{}/", self.item.item_id);
        let mut entries = Vec::new();
        let mut url = first.clone();
        for _ in 0..self.limits.max_list_pages {
            let reply = self
                .get(&url, None, self.limits.max_list_bytes.saturating_add(1))
                .await?;
            if reply.body.len() as u64 > self.limits.max_list_bytes {
                return Err(too_long(
                    "listing",
                    reply.body.len(),
                    self.limits.max_list_bytes,
                ));
            }
            entries.extend(parse_path_list(&reply.body, &item_prefix)?);
            match reply.header("x-ms-continuation").filter(|c| !c.is_empty()) {
                Some(token) => {
                    url = format!("{first}&continuation={}", encode_path_segment(token));
                }
                None => {
                    return Ok(LogListing {
                        entries,
                        complete: true,
                    });
                }
            }
        }
        Ok(LogListing {
            entries,
            complete: false,
        })
    }

    /// Reads `path`, or only its first `prefix` bytes when set. The
    /// transport is told how many bytes are wanted (the prefix, else one
    /// more than `max_read_bytes`). A longer reply to a prefix read is cut to the
    /// prefix; a whole-file read over `max_read_bytes` is an error, never a
    /// silently shortened file.
    pub async fn read_file(&self, path: &str, prefix: Option<u64>) -> Result<Vec<u8>, ApiError> {
        let url = self.read_url(path)?;
        let range = prefix.filter(|&n| n > 0).map(|n| (0, n - 1));
        let wanted = match range {
            Some((_, last)) => last + 1,
            None => self.limits.max_read_bytes.saturating_add(1),
        };
        let reply = self.get(&url, range, wanted).await?;
        let mut body = reply.body;
        match prefix {
            // A server that ignores Range still must not blow the budget.
            Some(n) => body.truncate(usize::try_from(n).unwrap_or(usize::MAX)),
            None if body.len() as u64 > self.limits.max_read_bytes => {
                return Err(too_long("file", body.len(), self.limits.max_read_bytes));
            }
            None => {}
        }
        Ok(body)
    }
}

#[async_trait::async_trait(?Send)]
impl<T: OneLakeTransport + ?Sized> LogStore for OneLakeClient<'_, T> {
    async fn list(&self, dir: &str) -> Result<LogListing, ApiError> {
        self.list_dir(dir).await
    }

    async fn read(&self, path: &str, prefix: Option<u64>) -> Result<Vec<u8>, ApiError> {
        self.read_file(path, prefix).await
    }
}

/// Parses a Path - List body, `{"paths":[{"name","isDirectory","contentLength","lastModified"}]}`.
/// ADLS sends booleans and numbers as strings; both forms are accepted.
/// Names are made relative to the item root by stripping `item_prefix`.
pub fn parse_path_list(body: &[u8], item_prefix: &str) -> Result<Vec<LogEntry>, ApiError> {
    let root: serde_json::Value = serde_json::from_slice(body)
        .map_err(|e| ApiError::InvalidResponse(format!("path list is not JSON: {e}")))?;
    let Some(paths) = root.get("paths").and_then(|p| p.as_array()) else {
        // An empty directory may answer with no `paths` at all.
        return Ok(Vec::new());
    };
    let flag = |v: Option<&serde_json::Value>| match v {
        Some(serde_json::Value::Bool(b)) => *b,
        Some(serde_json::Value::String(s)) => s.eq_ignore_ascii_case("true"),
        _ => false,
    };
    let number = |v: Option<&serde_json::Value>| match v {
        Some(serde_json::Value::Number(n)) => n.as_u64(),
        Some(serde_json::Value::String(s)) => s.trim().parse().ok(),
        _ => None,
    };
    Ok(paths
        .iter()
        .filter_map(|p| {
            let name = p.get("name")?.as_str()?;
            let name = name.strip_prefix(item_prefix).unwrap_or(name);
            Some(LogEntry {
                path: name.to_string(),
                is_dir: flag(p.get("isDirectory")),
                size: number(p.get("contentLength")).unwrap_or(0),
                last_modified: p
                    .get("lastModified")
                    .and_then(|v| v.as_str())
                    .and_then(parse_http_date),
            })
        })
        .collect())
}

/// RFC 1123 (`Tue, 10 Dec 2026 08:00:00 GMT`), as ADLS sends `lastModified`.
fn parse_http_date(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc2822(s.trim())
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    #[test]
    fn only_the_onelake_dfs_host_is_trusted() {
        for ok in [
            "https://onelake.dfs.fabric.microsoft.com/ws/item/Tables",
            "https://OneLake.DFS.Fabric.Microsoft.com/ws?resource=filesystem",
            "https://onelake.dfs.fabric.microsoft.com:443/ws/item",
            "https://onelake.dfs.fabric.microsoft.com",
        ] {
            assert!(is_trusted_onelake_url(ok), "{ok}");
        }
        for bad in [
            "http://onelake.dfs.fabric.microsoft.com/ws",
            "https://onelake.dfs.fabric.microsoft.com.evil.com/ws",
            "https://evil-onelake.dfs.fabric.microsoft.com/ws",
            "https://onelake.dfs.fabric.microsoft.co/ws",
            "https://onelake.blob.fabric.microsoft.com/ws",
            "https://onelake.dfs.fabric.microsoft.com@evil.com/ws",
            "https://user@onelake.dfs.fabric.microsoft.com/ws",
            "https://onelake.dfs.fabric.microsoft.com:8443/ws",
            "https://onelake.dfs.fabric.microsoft.com\\@evil.com/ws",
            "https://onelake.dfs.fabric.microsoft.com /ws",
            "https://onelake.dfs.fabric.microsoft.com\n.evil.com/ws",
            "https://onelakeXdfs.fabric.microsoft.com/ws",
            "https://api.fabric.microsoft.com/v1/workspaces",
            "onelake.dfs.fabric.microsoft.com/ws",
            "",
        ] {
            assert!(!is_trusted_onelake_url(bad), "{bad}");
        }
    }

    /// One request the fake saw: URL, bearer token and byte range.
    type Seen = (String, String, Option<(u64, u64)>);

    struct Fake {
        replies: RefCell<Vec<BinaryReply>>,
        seen: RefCell<Vec<Seen>>,
    }

    #[async_trait::async_trait(?Send)]
    impl OneLakeTransport for Fake {
        async fn get(
            &self,
            url: &str,
            bearer: &str,
            range: Option<(u64, u64)>,
        ) -> Result<BinaryReply, String> {
            self.seen
                .borrow_mut()
                .push((url.to_string(), bearer.to_string(), range));
            Ok(self.replies.borrow_mut().remove(0))
        }
    }

    fn reply(status: u16, headers: &[(&str, &str)], body: &str) -> BinaryReply {
        BinaryReply {
            status,
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: body.as_bytes().to_vec(),
        }
    }

    fn key() -> ResourceKey {
        ResourceKey {
            workspace_id: "ws-1".into(),
            item_id: "lh-1".into(),
        }
    }

    #[tokio::test]
    async fn lists_a_directory_across_continuation_pages() {
        let fake = Fake {
            replies: RefCell::new(vec![
                reply(
                    200,
                    &[("x-ms-continuation", "abc/+=")],
                    r#"{"paths":[{"name":"lh-1/Tables/orders","isDirectory":"true","lastModified":"Tue, 08 Dec 2026 08:00:00 GMT"}]}"#,
                ),
                reply(
                    200,
                    &[],
                    r#"{"paths":[{"name":"lh-1/Tables/notes.txt","contentLength":"12"}]}"#,
                ),
            ]),
            seen: RefCell::new(Vec::new()),
        };
        let client = OneLakeClient::new(&fake, "tok", key());
        let listing = client.list_dir("Tables").await.unwrap();
        assert!(listing.complete);
        assert_eq!(listing.entries.len(), 2);
        assert_eq!(listing.entries[0].path, "Tables/orders");
        assert!(listing.entries[0].is_dir);
        assert!(listing.entries[0].last_modified.is_some());
        assert_eq!(listing.entries[1].size, 12);
        let seen = fake.seen.borrow();
        assert_eq!(
            seen[0].0,
            "https://onelake.dfs.fabric.microsoft.com/ws-1?resource=filesystem&recursive=false&directory=lh-1/Tables"
        );
        assert_eq!(
            seen[1].0,
            "https://onelake.dfs.fabric.microsoft.com/ws-1?resource=filesystem&recursive=false&directory=lh-1/Tables&continuation=abc%2F%2B%3D"
        );
        assert_eq!(seen[0].1, "tok");
    }

    #[tokio::test]
    async fn listing_stops_at_the_page_budget_and_says_so() {
        let fake = Fake {
            replies: RefCell::new(vec![
                reply(200, &[("x-ms-continuation", "1")], r#"{"paths":[]}"#),
                reply(200, &[("x-ms-continuation", "2")], r#"{"paths":[]}"#),
            ]),
            seen: RefCell::new(Vec::new()),
        };
        let mut client = OneLakeClient::new(&fake, "tok", key());
        client.limits.max_list_pages = 2;
        let listing = client.list_dir("Tables").await.unwrap();
        assert!(!listing.complete);
    }

    #[tokio::test]
    async fn reads_a_prefix_with_a_range_and_maps_403() {
        let fake = Fake {
            replies: RefCell::new(vec![
                reply(206, &[], "0123456789"),
                reply(
                    403,
                    &[("x-ms-request-id", "r-1")],
                    r#"{"error":{"code":"AuthorizationPermissionMismatch","message":"no"}}"#,
                ),
            ]),
            seen: RefCell::new(Vec::new()),
        };
        let client = OneLakeClient::new(&fake, "tok", key());
        let body = client
            .read_file(
                "Tables/orders/_delta_log/00000000000000000000.json",
                Some(4),
            )
            .await
            .unwrap();
        // The fake ignored the range; the client still keeps the budget.
        assert_eq!(body, b"0123");
        assert_eq!(fake.seen.borrow()[0].2, Some((0, 3)));
        let err = client.read_file("Tables/x", None).await.unwrap_err();
        assert!(matches!(err, ApiError::Forbidden { .. }), "{err:?}");
        assert_eq!(err.request_id(), Some("r-1"));
    }

    #[tokio::test]
    async fn the_transport_is_told_the_bytes_wanted_and_longer_replies_are_refused() {
        struct Capped {
            body: Vec<u8>,
            caps: RefCell<Vec<u64>>,
        }
        #[async_trait::async_trait(?Send)]
        impl OneLakeTransport for Capped {
            async fn get(
                &self,
                _url: &str,
                _bearer: &str,
                _range: Option<(u64, u64)>,
            ) -> Result<BinaryReply, String> {
                // Ignores Range and any cap, like a transport not yet
                // streaming its bodies.
                Ok(BinaryReply {
                    status: 200,
                    headers: Vec::new(),
                    body: self.body.clone(),
                })
            }
            async fn get_capped(
                &self,
                url: &str,
                bearer: &str,
                range: Option<(u64, u64)>,
                max_bytes: u64,
            ) -> Result<BinaryReply, String> {
                self.caps.borrow_mut().push(max_bytes);
                self.get(url, bearer, range).await
            }
        }
        let transport = Capped {
            body: br#"{"paths":[]}"#.to_vec(),
            caps: RefCell::new(Vec::new()),
        };
        let mut client = OneLakeClient::new(&transport, "tok", key());
        client.limits.max_list_bytes = 8;
        client.limits.max_read_bytes = 8;
        // A prefix read is cut to the prefix.
        assert_eq!(
            client.read_file("Tables/x", Some(4)).await.unwrap().len(),
            4
        );
        // A whole-file read over the limit is an error, not a short file.
        let err = client.read_file("Tables/x", None).await.unwrap_err();
        assert!(
            matches!(&err, ApiError::InvalidResponse(m) if m.contains("8 byte limit")),
            "{err:?}"
        );
        let err = client.list_dir("Tables").await.unwrap_err();
        assert!(matches!(err, ApiError::InvalidResponse(_)), "{err:?}");
        assert_eq!(*transport.caps.borrow(), [4, 9, 9]);
        client.limits.max_list_bytes = 64;
        assert!(client.list_dir("Tables").await.unwrap().complete);
    }

    #[test]
    fn paths_are_encoded_and_cannot_leave_the_item() {
        let fake = Fake {
            replies: RefCell::new(vec![]),
            seen: RefCell::new(Vec::new()),
        };
        let client = OneLakeClient::new(&fake, "tok", key());
        assert_eq!(
            client
                .read_url("Tables/dbo/my table/_delta_log/_last_checkpoint")
                .unwrap(),
            "https://onelake.dfs.fabric.microsoft.com/ws-1/lh-1/Tables/dbo/my%20table/_delta_log/_last_checkpoint"
        );
        assert!(client.read_url("Tables/../../other").is_err());
        assert!(client.list_url("Tables/./x").is_err());
    }

    #[test]
    fn a_token_echoed_in_a_transport_error_is_masked() {
        struct Echo;
        #[async_trait::async_trait(?Send)]
        impl OneLakeTransport for Echo {
            async fn get(
                &self,
                _url: &str,
                bearer: &str,
                _range: Option<(u64, u64)>,
            ) -> Result<BinaryReply, String> {
                Err(format!("connection reset; header Bearer {bearer}"))
            }
        }
        let client = OneLakeClient::new(&Echo, "secret-token", key());
        let err = futures::executor::block_on(client.read_file("Tables/x", None)).unwrap_err();
        assert!(!err.to_string().contains("secret-token"), "{err}");
    }
}
