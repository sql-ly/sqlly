//! Transport-agnostic Fabric REST client. Read-only except
//! [`crate::refresh`] and [`crate::write_plan`], sent only when the user asks.
//!
//! The app supplies a [`FabricTransport`] (reqwest) and a [`Sleeper`]
//! (executor timer); tests supply scripted fakes. Tokens are passed per call
//! and never stored, logged or included in errors.

use crate::definition::{RawDefinition, parse_definition_response};
use crate::jobs::{ActivityRun, JobInstance, JobStatus};
use crate::model::{Inventory, Item, ResourceKey, Workspace};

pub const FABRIC_API_BASE: &str = "https://api.fabric.microsoft.com/v1";
/// Entra scope for Fabric REST tokens.
pub const FABRIC_SCOPE: &str = "https://api.fabric.microsoft.com/.default";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: Method,
    pub url: String,
    /// JSON body for a write or POST; `None` sends an empty body.
    pub body: Option<String>,
    /// The most reply-body bytes the client accepts. A transport should
    /// fail the request once the body is longer rather than hold it all in
    /// memory; the client refuses a longer body either way.
    pub max_body_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpReply {
    pub status: u16,
    /// Header names as received; lookups are case-insensitive.
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl HttpReply {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

#[async_trait::async_trait(?Send)]
pub trait FabricTransport {
    /// Sends `req` with `Authorization: Bearer {bearer}`. Network failures are
    /// `Err(message)`; any HTTP status is `Ok`.
    async fn send(&self, req: &HttpRequest, bearer: &str) -> Result<HttpReply, String>;
}

#[async_trait::async_trait(?Send)]
pub trait Sleeper {
    async fn sleep_secs(&self, secs: u64);
}

/// Failure classes the UI renders as distinct states (spec §13 reliability).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApiError {
    /// 401: token expired or wrong audience.
    Unauthorized {
        message: String,
        request_id: Option<String>,
    },
    /// 403: the identity lacks permission for this call.
    Forbidden {
        message: String,
        request_id: Option<String>,
    },
    NotFound {
        message: String,
        request_id: Option<String>,
    },
    /// 429 (or 430 capacity throttling) with the Retry-After seconds when sent.
    Throttled {
        retry_after_secs: Option<u64>,
        message: String,
    },
    /// 400-class errors whose errorCode says the operation is not supported
    /// for this item type / identity (e.g. `OperationNotSupportedForItem`).
    Unsupported {
        error_code: String,
        message: String,
    },
    /// Any other non-success status.
    Http {
        status: u16,
        error_code: Option<String>,
        message: String,
        request_id: Option<String>,
    },
    Transport(String),
    InvalidResponse(String),
    /// A Location / continuationUri pointed outside the Fabric API origin;
    /// the token is never sent there.
    UntrustedUrl(String),
    /// A long-running operation reported Failed. It had started, so a change
    /// can be in place in part.
    OperationFailed {
        message: String,
    },
    /// The check before a confirmed change failed, so it was not sent.
    NotSent {
        message: String,
    },
    /// Polling budget exhausted; the operation id is kept for a later recheck.
    OperationPending {
        operation_id: Option<String>,
    },
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fn with_request_id(
            f: &mut std::fmt::Formatter<'_>,
            text: &str,
            request_id: &Option<String>,
        ) -> std::fmt::Result {
            match request_id {
                Some(id) => write!(f, "{text} (request id {id})"),
                None => f.write_str(text),
            }
        }
        match self {
            Self::Unauthorized {
                message,
                request_id,
            } => with_request_id(f, &format!("Unauthorized: {message}"), request_id),
            Self::Forbidden {
                message,
                request_id,
            } => with_request_id(f, &format!("Forbidden: {message}"), request_id),
            Self::NotFound {
                message,
                request_id,
            } => with_request_id(f, &format!("Not found: {message}"), request_id),
            Self::Throttled {
                retry_after_secs: Some(s),
                message,
            } => {
                write!(f, "Throttled (retry after {s} s): {message}")
            }
            Self::Throttled {
                retry_after_secs: None,
                message,
            } => {
                write!(f, "Throttled: {message}")
            }
            Self::Unsupported {
                error_code,
                message,
            } => {
                write!(f, "Not supported ({error_code}): {message}")
            }
            Self::Http {
                status,
                error_code,
                message,
                request_id,
            } => {
                let text = match error_code {
                    Some(code) => format!("HTTP {status} ({code}): {message}"),
                    None => format!("HTTP {status}: {message}"),
                };
                with_request_id(f, &text, request_id)
            }
            Self::Transport(m) => write!(f, "Network error: {m}"),
            Self::InvalidResponse(m) => write!(f, "Invalid response: {m}"),
            Self::UntrustedUrl(u) => write!(f, "Refused to follow untrusted URL: {u}"),
            Self::OperationFailed { message } => write!(f, "Operation failed: {message}"),
            Self::NotSent { message } => write!(f, "Nothing was sent: {message}"),
            Self::OperationPending {
                operation_id: Some(id),
            } => {
                write!(f, "Operation {id} is still running")
            }
            Self::OperationPending { operation_id: None } => {
                f.write_str("Operation is still running")
            }
        }
    }
}

impl std::error::Error for ApiError {}

impl ApiError {
    /// The coarse kind a failed workspace listing is explained with.
    pub fn listing_failure(&self) -> crate::model::ListingFailure {
        use crate::model::ListingFailure;
        match self {
            Self::Forbidden { .. } => ListingFailure::NoAccess,
            Self::Unauthorized { .. } => ListingFailure::SignInExpired,
            Self::NotFound { .. } => ListingFailure::NotFound,
            Self::Throttled { .. } => ListingFailure::Throttled,
            _ => ListingFailure::Other,
        }
    }

    /// Short service code: the Fabric errorCode when the variant keeps it,
    /// else `HTTP <status>`; `None` when no HTTP reply was involved.
    pub fn code(&self) -> Option<String> {
        match self {
            Self::Unauthorized { .. } => Some("HTTP 401".into()),
            Self::Forbidden { .. } => Some("HTTP 403".into()),
            Self::NotFound { .. } => Some("HTTP 404".into()),
            Self::Throttled { .. } => Some("HTTP 429".into()),
            Self::Unsupported { error_code, .. } => Some(error_code.clone()),
            Self::Http {
                status, error_code, ..
            } => Some(match error_code {
                Some(code) => format!("HTTP {status} {code}"),
                None => format!("HTTP {status}"),
            }),
            _ => None,
        }
    }

    /// The service's request ID, when the reply carried one.
    pub fn request_id(&self) -> Option<&str> {
        match self {
            Self::Unauthorized { request_id, .. }
            | Self::Forbidden { request_id, .. }
            | Self::NotFound { request_id, .. }
            | Self::Http { request_id, .. } => request_id.as_deref(),
            _ => None,
        }
    }
}

/// Percent-encodes one URL path segment (RFC 3986 unreserved kept).
pub fn encode_path_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

const TRUSTED_HOST: &str = "api.fabric.microsoft.com";

/// The host and the rest (path, query) of an `https://` URL a token may be
/// sent to. `None` for any other scheme, userinfo, a port other than 443, a
/// backslash, whitespace or control character anywhere, or an authority
/// followed directly by `?` or `#`. Every check that decides whether a URL
/// the service returned gets a token starts here, so they cannot drift.
pub(crate) fn https_authority(url: &str) -> Option<(&str, &str)> {
    if url
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
    {
        return None;
    }
    let (scheme, rest) = url.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(authority_end);
    if authority.contains('@') || !(tail.is_empty() || tail.starts_with('/')) {
        return None;
    }
    let host = match authority.split_once(':') {
        Some((host, "443")) => host,
        Some(_) => return None,
        None => authority,
    };
    Some((host, tail))
}

/// True only for `https://api.fabric.microsoft.com/...` (exact host, https,
/// no userinfo, default port). Used before attaching a token to any URL the
/// service returned (Location, continuationUri).
pub fn is_trusted_api_url(url: &str) -> bool {
    https_authority(url).is_some_and(|(host, _)| host.eq_ignore_ascii_case(TRUSTED_HOST))
}

/// The operation ID from a Power BI backend operation URL,
/// `https://<host>.analysis.windows.net/v1/operations/<uuid>` (https, default
/// port, no userinfo, nothing after the ID but a query string). Only the ID is
/// kept; the caller polls it on the Fabric API, never on this host.
pub fn power_bi_operation_id(url: &str) -> Option<&str> {
    const SUFFIX: &str = ".analysis.windows.net";
    const PREFIX: &str = "/v1/operations/";
    let (host, tail) = https_authority(url)?;
    let label = host
        .len()
        .checked_sub(SUFFIX.len())
        .filter(|&n| n > 0 && host[n..].eq_ignore_ascii_case(SUFFIX))
        .map(|n| &host[..n])?;
    if !label
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
        || label.starts_with(['-', '.'])
        || label.ends_with(['-', '.'])
        || label.contains("..")
    {
        return None;
    }
    let path = tail.split_once('?').map_or(tail, |(p, _)| p);
    let id = path.strip_prefix(PREFIX)?;
    let is_uuid = id.len() == 36
        && id.char_indices().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_hexdigit(),
        });
    is_uuid.then_some(id)
}

/// True when `url` is `base` itself or a path/query under it (not merely a
/// string prefix like `base.evil.com`).
fn is_under_base(url: &str, base: &str) -> bool {
    let base = base.trim_end_matches('/');
    !base.is_empty()
        && url
            .strip_prefix(base)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '?']))
}

fn parse_retry_after(reply: &HttpReply) -> Option<u64> {
    reply.header("Retry-After")?.trim().parse().ok()
}

pub(crate) fn json_str(v: &serde_json::Value, key: &str) -> Option<String> {
    v.get(key)?.as_str().map(str::to_string)
}

pub(crate) fn non_empty(s: Option<String>) -> Option<String> {
    s.filter(|s| !s.is_empty())
}

fn is_unsupported_code(code: &str) -> bool {
    code.contains("NotSupported") || code.starts_with("Unsupported")
}

/// Maps a reply to `Ok(())` for 2xx, else the matching [`ApiError`], parsing
/// the Fabric error body `{errorCode, message, requestId}` when present and
/// `Retry-After` (seconds) for 429/430.
pub fn classify(reply: &HttpReply) -> Result<(), ApiError> {
    let status = reply.status;
    if (200..300).contains(&status) {
        return Ok(());
    }
    let body: Option<serde_json::Value> = serde_json::from_str(&reply.body).ok();
    // Some endpoints nest the error under `error: {code, message}`.
    let nested = body.as_ref().and_then(|b| b.get("error"));
    let field = |top: &str, inner: &str| -> Option<String> {
        non_empty(body.as_ref().and_then(|b| json_str(b, top)))
            .or_else(|| non_empty(nested.and_then(|e| json_str(e, inner))))
    };
    let error_code = field("errorCode", "code");
    let message = field("message", "message").unwrap_or_else(|| format!("HTTP {status}"));
    let request_id = field("requestId", "requestId")
        .or_else(|| non_empty(reply.header("RequestId").map(str::to_string)))
        .or_else(|| non_empty(reply.header("x-ms-request-id").map(str::to_string)));
    Err(match status {
        401 => ApiError::Unauthorized {
            message,
            request_id,
        },
        403 => ApiError::Forbidden {
            message,
            request_id,
        },
        404 => ApiError::NotFound {
            message,
            request_id,
        },
        429 | 430 => ApiError::Throttled {
            retry_after_secs: parse_retry_after(reply),
            message,
        },
        400 if error_code.as_deref().is_some_and(is_unsupported_code) => ApiError::Unsupported {
            error_code: error_code.unwrap_or_default(),
            message,
        },
        _ => ApiError::Http {
            status,
            error_code,
            message,
            request_id,
        },
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub continuation_token: Option<String>,
    pub continuation_uri: Option<String>,
}

/// `GET /workspaces` body: `{value:[{id,displayName,description,capacityId}],continuationToken,continuationUri}`.
/// Fills `environment` with [`crate::model::environment_from_name`].
pub fn parse_workspaces_page(body: &str) -> Result<Page<Workspace>, ApiError> {
    parse_page(body, |v| {
        let id = required_str(v, "id")?;
        let display_name = json_str(v, "displayName").unwrap_or_default();
        Ok(Workspace {
            environment: crate::model::environment_from_name(&display_name),
            id,
            display_name,
            description: non_empty(json_str(v, "description")),
            capacity_id: non_empty(json_str(v, "capacityId")),
        })
    })
}

pub(crate) fn required_str(v: &serde_json::Value, key: &str) -> Result<String, ApiError> {
    non_empty(json_str(v, key))
        .ok_or_else(|| ApiError::InvalidResponse(format!("list entry is missing `{key}`")))
}

/// A failure reason on one line. A warehouse ends its errors with the whole
/// script that failed, which is left out.
pub(crate) fn short_reason(message: &str) -> String {
    const MAX: usize = 600;
    let reason = message.split("The executed script:").next().unwrap_or("");
    let reason = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    match reason.char_indices().nth(MAX) {
        Some((end, _)) => format!("{}…", &reason[..end]),
        None => reason,
    }
}

pub(crate) fn parse_page<U>(
    body: &str,
    entry: impl Fn(&serde_json::Value) -> Result<U, ApiError>,
) -> Result<Page<U>, ApiError> {
    let root: serde_json::Value = serde_json::from_str(body)
        .map_err(|e| ApiError::InvalidResponse(format!("list body is not JSON: {e}")))?;
    let values = root
        .get("value")
        .and_then(|v| v.as_array())
        .ok_or_else(|| ApiError::InvalidResponse("list body has no `value` array".into()))?;
    let items = values.iter().map(entry).collect::<Result<Vec<_>, _>>()?;
    Ok(Page {
        items,
        continuation_token: non_empty(json_str(&root, "continuationToken")),
        continuation_uri: non_empty(json_str(&root, "continuationUri")),
    })
}

/// RFC 3339, or the zone-less `2024-06-21T08:33:07.0533333` Fabric also
/// sends (treated as UTC).
pub(crate) fn parse_utc(v: &serde_json::Value, key: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    let raw = v.get(key)?.as_str()?.trim();
    if let Ok(t) = chrono::DateTime::parse_from_rfc3339(raw) {
        return Some(t.with_timezone(&chrono::Utc));
    }
    chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%.f")
        .ok()
        .map(|n| n.and_utc())
}

/// `GET /workspaces/{id}/items` body: `{value:[{id,type,displayName,description,workspaceId,folderId}],…}`.
/// `workspace_id` is used when an entry omits `workspaceId`.
pub fn parse_items_page(body: &str, workspace_id: &str) -> Result<Page<Item>, ApiError> {
    parse_page(body, |v| {
        Ok(Item {
            key: ResourceKey {
                workspace_id: non_empty(json_str(v, "workspaceId"))
                    .unwrap_or_else(|| workspace_id.to_string()),
                item_id: required_str(v, "id")?,
            },
            item_type: crate::model::ItemType::from_api(&required_str(v, "type")?),
            display_name: json_str(v, "displayName").unwrap_or_default(),
            description: non_empty(json_str(v, "description")),
            folder_id: non_empty(json_str(v, "folderId")),
        })
    })
}

/// `GET …/items/{id}/jobs/instances` body: `{value:[{id,itemId,jobType,invokeType,status,failureReason:{errorCode,message},rootActivityId,startTimeUtc,endTimeUtc}],…}`.
pub fn parse_job_instances_page(
    body: &str,
    item: &ResourceKey,
) -> Result<Page<JobInstance>, ApiError> {
    parse_page(body, |v| {
        let failure = v.get("failureReason").filter(|f| f.is_object());
        Ok(JobInstance {
            id: required_str(v, "id")?,
            item: ResourceKey {
                workspace_id: item.workspace_id.clone(),
                item_id: non_empty(json_str(v, "itemId")).unwrap_or_else(|| item.item_id.clone()),
            },
            job_type: json_str(v, "jobType").unwrap_or_default(),
            invoke_type: json_str(v, "invokeType").unwrap_or_default(),
            status: JobStatus::from_api(&json_str(v, "status").unwrap_or_default()),
            failure_code: non_empty(failure.and_then(|f| json_str(f, "errorCode"))),
            failure_message: non_empty(failure.and_then(|f| json_str(f, "message"))),
            root_activity_id: non_empty(json_str(v, "rootActivityId")),
            start: parse_utc(v, "startTimeUtc"),
            end: parse_utc(v, "endTimeUtc"),
        })
    })
}

/// `queryactivityruns` answers with a bare array; a `value` wrapper is
/// accepted too. Activities without a name are dropped.
pub fn parse_activity_runs(body: &str) -> Result<Vec<ActivityRun>, ApiError> {
    parse_activity_runs_page(body).map(|(runs, _)| runs)
}

pub(crate) fn parse_activity_runs_page(
    body: &str,
) -> Result<(Vec<ActivityRun>, Option<String>), ApiError> {
    let v: serde_json::Value = serde_json::from_str(body)
        .map_err(|e| ApiError::InvalidResponse(format!("activity runs are not JSON: {e}")))?;
    let list = v
        .as_array()
        .or_else(|| v.get("value").and_then(|x| x.as_array()))
        .ok_or_else(|| ApiError::InvalidResponse("activity runs are not a list".into()))?;
    let token = non_empty(json_str(&v, "continuationToken"));
    let runs = list
        .iter()
        .filter_map(|a| {
            Some(ActivityRun {
                name: non_empty(json_str(a, "activityName"))?,
                activity_type: json_str(a, "activityType").unwrap_or_default(),
                status: json_str(a, "status").unwrap_or_default(),
                input: a.get("input").cloned().unwrap_or_default(),
                output: a.get("output").cloned().unwrap_or_default(),
            })
        })
        .collect();
    Ok((runs, token))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClientLimits {
    /// Pages fetched per listing before stopping and reporting partial.
    pub max_pages: usize,
    /// Status polls for one long-running operation.
    pub max_operation_polls: usize,
    /// The same for a confirmed change, which can run far longer than a read
    /// and must not look unfinished while it does.
    pub max_write_polls: usize,
    /// Wait used when a 202 carries no Retry-After.
    pub default_retry_after_secs: u64,
    /// Longest wait between two status polls of a long-running operation;
    /// a larger Retry-After on a 202 or a status reply is clamped.
    pub max_retry_after_secs: u64,
    /// Longest Retry-After honored after a throttled (429) reply. Kept well
    /// above the poll clamp: asking again before Fabric said to is refused
    /// again and uses up a retry.
    pub max_throttle_wait_secs: u64,
    /// Times one throttled request is tried again, each after its
    /// Retry-After.
    pub max_throttle_retries: usize,
    /// Workspaces whose items are listed at the same time by
    /// [`FabricClient::load_inventory`].
    pub inventory_concurrency: usize,
    /// Largest reply body accepted, in bytes; told to the transport with
    /// every request.
    pub max_body_bytes: u64,
}

impl Default for ClientLimits {
    fn default() -> Self {
        Self {
            max_pages: 50,
            max_operation_polls: 30,
            max_write_polls: 240,
            default_retry_after_secs: 2,
            max_retry_after_secs: 30,
            max_throttle_wait_secs: 120,
            max_throttle_retries: crate::run_history::THROTTLE_RETRIES,
            inventory_concurrency: 4,
            max_body_bytes: 256 * 1024 * 1024,
        }
    }
}

/// A listing result plus whether pagination finished within budget.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listing<T> {
    pub items: Vec<T>,
    pub complete: bool,
}

pub struct FabricClient<'a, T: FabricTransport + ?Sized, S: Sleeper + ?Sized> {
    pub transport: &'a T,
    pub sleeper: &'a S,
    pub token: &'a str,
    pub limits: ClientLimits,
    /// Overridable for tests; defaults to [`FABRIC_API_BASE`].
    pub base_url: &'a str,
}

impl<'a, T: FabricTransport + ?Sized, S: Sleeper + ?Sized> FabricClient<'a, T, S> {
    pub fn new(transport: &'a T, sleeper: &'a S, token: &'a str) -> Self {
        Self {
            transport,
            sleeper,
            token,
            limits: ClientLimits::default(),
            base_url: FABRIC_API_BASE,
        }
    }

    /// A client for another service, with a token minted for
    /// [`Plane::scope`](crate::plane::Plane::scope).
    pub fn for_plane(
        plane: crate::plane::Plane,
        transport: &'a T,
        sleeper: &'a S,
        token: &'a str,
    ) -> Self {
        Self {
            base_url: plane.base_url(),
            ..Self::new(transport, sleeper, token)
        }
    }

    /// Whether `url` is on the service this client's token is for.
    pub(crate) fn is_own_url(&self, url: &str) -> bool {
        is_under_base(url, self.base_url)
    }

    /// Follows `continuationUri` (validated with [`is_trusted_api_url`] unless
    /// it starts with `base_url`) or appends `continuationToken`
    /// (percent-encoded) until done or `max_pages`.
    pub async fn list_workspaces(&self) -> Result<Listing<Workspace>, ApiError> {
        let url = format!("{}/workspaces", self.base());
        self.list_paged(url, parse_workspaces_page).await
    }

    pub async fn list_items(&self, workspace_id: &str) -> Result<Listing<Item>, ApiError> {
        let url = format!(
            "{}/workspaces/{}/items",
            self.base(),
            encode_path_segment(workspace_id)
        );
        self.list_paged(url, |body| parse_items_page(body, workspace_id))
            .await
    }

    pub(crate) fn base(&self) -> &str {
        self.base_url.trim_end_matches('/')
    }

    pub(crate) fn item_url(&self, key: &ResourceKey) -> String {
        format!(
            "{}/workspaces/{}/items/{}",
            self.base(),
            encode_path_segment(&key.workspace_id),
            encode_path_segment(&key.item_id)
        )
    }

    /// Checks a service-returned URL before the token is attached to it.
    fn trusted(&self, url: &str) -> Result<(), ApiError> {
        // Another plane's token must not follow a link to Fabric REST.
        let on_fabric = [
            crate::plane::Plane::PowerBi,
            crate::plane::Plane::Arm,
            crate::plane::Plane::OneLake,
            crate::plane::Plane::LogAnalytics,
        ]
        .iter()
        .all(|p| p.base_url() != self.base_url);
        if self.is_own_url(url) || (on_fabric && is_trusted_api_url(url)) {
            Ok(())
        } else {
            Err(ApiError::UntrustedUrl(url.to_string()))
        }
    }

    /// The URL to poll for a long-running operation's `Location`. A trusted
    /// Location is used as is. For notebooks, semantic models and reports a
    /// real tenant answers with a Power BI backend host instead
    /// (`https://wabi-…-redirect.analysis.windows.net/v1/operations/{id}`); the
    /// same operation is served on the Fabric API, so it is polled there and
    /// the token never goes to the other host. Anything else is refused.
    fn operation_location(&self, location: &str) -> Result<String, ApiError> {
        if self.trusted(location).is_ok() {
            return Ok(location.to_string());
        }
        power_bi_operation_id(location)
            .map(|id| format!("{}/operations/{id}", self.base()))
            .ok_or_else(|| ApiError::UntrustedUrl(location.to_string()))
    }

    async fn send(&self, method: Method, url: &str) -> Result<HttpReply, ApiError> {
        self.send_with(method, url, None).await
    }

    pub(crate) async fn send_with(
        &self,
        method: Method,
        url: &str,
        body: Option<String>,
    ) -> Result<HttpReply, ApiError> {
        let req = HttpRequest {
            method,
            url: url.to_string(),
            body,
            max_body_bytes: self.limits.max_body_bytes,
        };
        let reply = self.transport.send(&req, self.token).await.map_err(|e| {
            // A transport could echo the header back; never surface the token.
            let msg = if self.token.is_empty() {
                e
            } else {
                e.replace(self.token, "***")
            };
            ApiError::Transport(msg)
        })?;
        let len = reply.body.len() as u64;
        if len > self.limits.max_body_bytes {
            return Err(ApiError::InvalidResponse(format!(
                "the reply is {len} bytes, over the {} byte limit",
                self.limits.max_body_bytes
            )));
        }
        Ok(reply)
    }

    /// How long to wait after a throttled (429) reply: its Retry-After, or
    /// the default wait when it sent none, up to `max_throttle_wait_secs`.
    pub fn throttle_wait(&self, retry_after_secs: Option<u64>) -> u64 {
        retry_after_secs
            .unwrap_or(self.limits.default_retry_after_secs)
            .min(self.limits.max_throttle_wait_secs)
    }

    /// The `(default, longest)` throttle waits, as
    /// [`crate::run_history::sweep`] takes them.
    pub fn throttle_waits(&self) -> (u64, u64) {
        (
            self.limits.default_retry_after_secs,
            self.limits.max_throttle_wait_secs,
        )
    }

    /// Runs `call`; after a throttled reply waits [`Self::throttle_wait`]
    /// and runs it again, up to `max_throttle_retries` times. Only for
    /// reads: a write is never sent twice.
    pub(crate) async fn retry_throttled<R, Fut>(
        &self,
        call: impl Fn() -> Fut,
    ) -> Result<R, ApiError>
    where
        Fut: std::future::Future<Output = Result<R, ApiError>>,
    {
        let mut tries = 0;
        loop {
            match call().await {
                Err(ApiError::Throttled {
                    retry_after_secs, ..
                }) if tries < self.limits.max_throttle_retries => {
                    tries += 1;
                    self.sleeper
                        .sleep_secs(self.throttle_wait(retry_after_secs))
                        .await;
                }
                other => return other,
            }
        }
    }

    pub(crate) async fn get_ok(&self, url: &str) -> Result<HttpReply, ApiError> {
        let reply = self.send(Method::Get, url).await?;
        classify(&reply)?;
        Ok(reply)
    }

    pub(crate) async fn list_paged<U>(
        &self,
        first_url: String,
        parse: impl Fn(&str) -> Result<Page<U>, ApiError>,
    ) -> Result<Listing<U>, ApiError> {
        let mut items = Vec::new();
        let mut url = first_url.clone();
        for _ in 0..self.limits.max_pages {
            let reply = self.get_ok(&url).await?;
            let page = parse(&reply.body)?;
            items.extend(page.items);
            url = if let Some(uri) = page.continuation_uri {
                self.trusted(&uri)?;
                uri
            } else if let Some(token) = page.continuation_token {
                let sep = if first_url.contains('?') { '&' } else { '?' };
                format!(
                    "{first_url}{sep}continuationToken={}",
                    encode_path_segment(&token)
                )
            } else {
                return Ok(Listing {
                    items,
                    complete: true,
                });
            };
        }
        Ok(Listing {
            items,
            complete: false,
        })
    }

    /// Lists workspaces, then each workspace's items with up to
    /// `inventory_concurrency` listings in flight. A throttled listing waits
    /// its Retry-After and is tried again; when Fabric keeps throttling, no
    /// further workspace is asked for and the ones left are reported as
    /// throttled rather than each being sent into the same refusal. A
    /// workspace whose item listing fails is recorded in `failed_workspaces`
    /// (not fatal); `complete` is false if any listing was partial or
    /// failed. Items keep the workspaces' order.
    pub async fn load_inventory(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Inventory, ApiError> {
        let workspaces = self.retry_throttled(|| self.list_workspaces()).await?;
        let mut complete = workspaces.complete;
        let order: Vec<usize> = (0..workspaces.items.len()).collect();
        let swept = crate::run_history::sweep(
            &order,
            self.limits.inventory_concurrency,
            self.limits.max_throttle_retries,
            self.sleeper,
            self.throttle_waits(),
            |i: usize| self.list_items(&workspaces.items[i].id),
            |_, _| {},
        )
        .await;
        let mut listed: Vec<Option<Result<Listing<Item>, ApiError>>> =
            order.iter().map(|_| None).collect();
        let mut throttle = None;
        for (i, result) in swept.done {
            if let Err(e @ ApiError::Throttled { .. }) = &result {
                throttle.get_or_insert_with(|| e.clone());
            }
            listed[i] = Some(result);
        }
        let mut items = Vec::new();
        let mut failed_workspaces = Vec::new();
        for (ws, result) in workspaces.items.iter().zip(listed) {
            let e = match result {
                Some(Ok(listing)) => {
                    complete &= listing.complete;
                    items.extend(listing.items);
                    continue;
                }
                Some(Err(e)) => e,
                // Never asked for: the sweep stopped on throttling.
                None => throttle.clone().unwrap_or_else(|| ApiError::Throttled {
                    retry_after_secs: None,
                    message: "Fabric was throttling requests".into(),
                }),
            };
            complete = false;
            failed_workspaces.push(crate::model::FailedWorkspace {
                id: ws.id.clone(),
                name: ws.display_name.clone(),
                reason: e.to_string(),
                kind: e.listing_failure(),
                code: e.code(),
                request_id: e.request_id().map(str::to_string),
            });
        }
        Ok(Inventory {
            workspaces: workspaces.items,
            items,
            failed_workspaces,
            complete,
            source: crate::model::FactSource::FabricRest,
            observed_at: now,
        })
    }

    /// `POST …/items/{id}/getDefinition`. 200 returns the body; 202 polls the
    /// `Location` (must be trusted) honoring Retry-After until the operation
    /// status is `Succeeded`, then GETs `{operation}/result`. `Failed` →
    /// `OperationFailed`; budget exhausted → `OperationPending` with the
    /// `x-ms-operation-id`. The call reads only, so a throttled POST is sent
    /// again after its Retry-After (`max_throttle_retries` times).
    pub async fn get_definition(&self, key: &ResourceKey) -> Result<RawDefinition, ApiError> {
        let url = format!("{}/getDefinition", self.item_url(key));
        let reply = self
            .retry_throttled(|| async {
                let reply = self.send(Method::Post, &url).await?;
                classify(&reply)?;
                Ok(reply)
            })
            .await?;
        let body = self.finish_operation(reply, true).await?;
        parse_definition_response(body.as_deref().unwrap_or_default())
    }

    /// The body of a reply that may be a long-running operation. A 200 is
    /// its own answer. A 202 polls the `Location` (must be trusted)
    /// honoring Retry-After until the status is `Succeeded`, then GETs
    /// `{operation}/result` when `with_result` (`None` otherwise). `Failed`
    /// → `OperationFailed`; budget exhausted → `OperationPending` with the
    /// `x-ms-operation-id`. A throttled (429) or 5xx status poll does not
    /// lose the operation: it is waited out and polled again within the same
    /// budget. The first request is never sent again from here.
    pub(crate) async fn finish_operation(
        &self,
        reply: HttpReply,
        with_result: bool,
    ) -> Result<Option<String>, ApiError> {
        self.follow_operation(reply, with_result, self.limits.max_operation_polls, false)
            .await
    }

    /// [`Self::finish_operation`] for a confirmed change: it waits longer, and
    /// a status poll that gets no answer does not end it.
    pub(crate) async fn finish_write(&self, reply: HttpReply) -> Result<Option<String>, ApiError> {
        self.follow_operation(reply, false, self.limits.max_write_polls, true)
            .await
    }

    async fn follow_operation(
        &self,
        reply: HttpReply,
        with_result: bool,
        polls: usize,
        through_network_errors: bool,
    ) -> Result<Option<String>, ApiError> {
        classify(&reply)?;
        if reply.status != 202 {
            return Ok(Some(reply.body));
        }
        let location = non_empty(reply.header("Location").map(|s| s.trim().to_string()))
            .ok_or_else(|| ApiError::InvalidResponse("202 without a Location header".into()))?;
        let location = self.operation_location(&location)?;
        let operation_id = non_empty(
            reply
                .header("x-ms-operation-id")
                .map(|s| s.trim().to_string()),
        );
        let mut wait = self.retry_after(&reply);
        for _ in 0..polls {
            self.sleeper.sleep_secs(wait).await;
            let poll = match self.send(Method::Get, &location).await {
                Err(ApiError::Transport(_)) if through_network_errors => continue,
                poll => poll?,
            };
            match classify(&poll) {
                Ok(()) => {}
                Err(ApiError::Throttled {
                    retry_after_secs, ..
                }) => {
                    wait = self.throttle_wait(retry_after_secs);
                    continue;
                }
                Err(ApiError::Http { status, .. }) if status >= 500 => {
                    wait = self.retry_after(&poll);
                    continue;
                }
                Err(e) => return Err(e),
            }
            let state: serde_json::Value = serde_json::from_str(&poll.body).map_err(|e| {
                ApiError::InvalidResponse(format!("operation status is not JSON: {e}"))
            })?;
            match state.get("status").and_then(|s| s.as_str()) {
                Some("Succeeded") => {
                    if !with_result {
                        return Ok(None);
                    }
                    let result_url = operation_result_url(&location);
                    let result = self.retry_throttled(|| self.get_ok(&result_url)).await?;
                    return Ok(Some(result.body));
                }
                Some("Failed" | "Canceled" | "Cancelled") => {
                    let status_word = state
                        .get("status")
                        .and_then(|s| s.as_str())
                        .unwrap_or("Failed");
                    let message = state
                        .get("error")
                        .and_then(|e| non_empty(json_str(e, "message")))
                        .unwrap_or_else(|| {
                            if status_word.starts_with("Cancel") {
                                "The operation was canceled.".into()
                            } else {
                                "The operation failed without details.".into()
                            }
                        });
                    let details = state
                        .get("error")
                        .and_then(|e| e.get("moreDetails"))
                        .and_then(|d| d.as_array())
                        .into_iter()
                        .flatten()
                        .filter_map(|d| non_empty(json_str(d, "message")))
                        .map(|m| short_reason(&m));
                    return Err(ApiError::OperationFailed {
                        message: std::iter::once(message)
                            .chain(details)
                            .collect::<Vec<_>>()
                            .join("\n"),
                    });
                }
                Some(_) => wait = self.retry_after(&poll),
                None => {
                    return Err(ApiError::InvalidResponse(
                        "operation status has no `status`".into(),
                    ));
                }
            }
        }
        Err(ApiError::OperationPending { operation_id })
    }

    /// Reads several definitions with up to `concurrency` requests in flight.
    /// Fabric answers most notebook, model and report reads with a 202 and a
    /// Retry-After of about 20 seconds, so one at a time made a workspace of
    /// eighteen items take minutes. `on_each` runs as each read finishes, in
    /// completion order. Once a read is still throttled after its retries no
    /// new read starts; reads already running finish. Keys never started are absent from the result.
    pub async fn get_definitions(
        &self,
        keys: &[ResourceKey],
        concurrency: usize,
        mut on_each: impl FnMut(&ResourceKey, &Result<RawDefinition, ApiError>),
    ) -> Vec<(ResourceKey, Result<RawDefinition, ApiError>)> {
        use futures::StreamExt as _;
        use futures::stream::FuturesUnordered;

        let fetch = |key: &ResourceKey| {
            let key = key.clone();
            async move {
                let result = self.get_definition(&key).await;
                (key, result)
            }
        };
        let mut waiting = keys.iter();
        let mut running = FuturesUnordered::new();
        for key in waiting.by_ref().take(concurrency.max(1)) {
            running.push(fetch(key));
        }
        let mut throttled = false;
        let mut out = Vec::with_capacity(keys.len());
        while let Some((key, result)) = running.next().await {
            throttled |= matches!(result, Err(ApiError::Throttled { .. }));
            on_each(&key, &result);
            out.push((key, result));
            if !throttled && let Some(next) = waiting.next() {
                running.push(fetch(next));
            }
        }
        out
    }

    /// The activities of one pipeline run (`POST …/datapipelines/pipelineruns/
    /// {jobId}/queryactivityruns`). Fabric requires a time window; the run's
    /// own start and end, widened by a day each way, cover every activity.
    pub async fn query_activity_runs(
        &self,
        run: &JobInstance,
    ) -> Result<Vec<ActivityRun>, ApiError> {
        let url = format!(
            "{}/workspaces/{}/datapipelines/pipelineruns/{}/queryactivityruns",
            self.base(),
            encode_path_segment(&run.item.workspace_id),
            encode_path_segment(&run.id)
        );
        let day = chrono::Duration::days(1);
        let start = run.start.or(run.end).unwrap_or_else(chrono::Utc::now);
        let end = run.end.unwrap_or_else(chrono::Utc::now);
        let after = (start - day).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let before = (end + day).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let mut all = Vec::new();
        let mut continuation: Option<String> = None;
        for _ in 0..self.limits.max_pages {
            let mut body = serde_json::json!({
                "filters": [],
                "orderBy": [{ "orderBy": "ActivityRunStart", "order": "DESC" }],
                "lastUpdatedAfter": after,
                "lastUpdatedBefore": before,
            });
            if let Some(tok) = &continuation {
                body["continuationToken"] = serde_json::Value::String(tok.clone());
            }
            let payload = body.to_string();
            let reply = self
                .retry_throttled(|| async {
                    let r = self
                        .send_with(Method::Post, &url, Some(payload.clone()))
                        .await?;
                    classify(&r)?;
                    Ok(r)
                })
                .await?;
            let (page_runs, next) = parse_activity_runs_page(&reply.body)?;
            all.extend(page_runs);
            match next {
                Some(tok) => continuation = Some(tok),
                None => break,
            }
        }
        Ok(all)
    }

    pub async fn list_job_instances(
        &self,
        key: &ResourceKey,
    ) -> Result<Listing<JobInstance>, ApiError> {
        let url = format!("{}/jobs/instances", self.item_url(key));
        self.list_paged(url, |body| parse_job_instances_page(body, key))
            .await
    }

    /// The wait before the next status poll of a long-running operation.
    pub(crate) fn retry_after(&self, reply: &HttpReply) -> u64 {
        parse_retry_after(reply)
            .unwrap_or(self.limits.default_retry_after_secs)
            .min(self.limits.max_retry_after_secs)
    }
}

/// `{operation}/result`, keeping any query string after the path.
fn operation_result_url(location: &str) -> String {
    let (path, query) = match location.find('?') {
        Some(i) => location.split_at(i),
        None => (location, ""),
    };
    format!("{}/result{query}", path.trim_end_matches('/'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{FakeSleeper, FakeTransport, reply, reply_h, run};
    use std::cell::RefCell;
    use std::collections::VecDeque;

    const TOKEN: &str = "secret-token-value";
    const BASE: &str = FABRIC_API_BASE;

    fn key() -> ResourceKey {
        ResourceKey {
            workspace_id: "ws-1".into(),
            item_id: "item-1".into(),
        }
    }

    fn ws_page(ids: &[&str], extra: &str) -> String {
        let values: Vec<String> = ids
            .iter()
            .map(|id| format!(r#"{{"id":"{id}","displayName":"WS {id}"}}"#))
            .collect();
        format!(r#"{{"value":[{}]{extra}}}"#, values.join(","))
    }

    fn assert_no_token(err: &ApiError) {
        assert!(!format!("{err:?}").contains(TOKEN));
        assert!(!err.to_string().contains(TOKEN));
    }

    #[test]
    fn header_lookup_ignores_case() {
        let r = reply_h(200, &[("Retry-After", "5")], "");
        assert_eq!(r.header("retry-after"), Some("5"));
        assert_eq!(r.header("RETRY-AFTER"), Some("5"));
        assert_eq!(r.header("Location"), None);
    }

    #[test]
    fn path_segments_are_percent_encoded() {
        assert_eq!(encode_path_segment("abc-1.2_3~"), "abc-1.2_3~");
        assert_eq!(encode_path_segment("a b/c?d"), "a%20b%2Fc%3Fd");
        assert_eq!(encode_path_segment("é"), "%C3%A9");
        assert_eq!(encode_path_segment("a+b=="), "a%2Bb%3D%3D");
    }

    #[test]
    fn trusted_url_accepts_only_the_fabric_origin() {
        for ok in [
            "https://api.fabric.microsoft.com/v1/workspaces",
            "https://API.Fabric.Microsoft.com/v1/x?y=1",
            "https://api.fabric.microsoft.com:443/v1/x",
            "https://api.fabric.microsoft.com",
        ] {
            assert!(is_trusted_api_url(ok), "{ok}");
        }
        for bad in [
            "http://api.fabric.microsoft.com/v1",
            "https://api.fabric.microsoft.com.evil.com/v1",
            "https://evil.com/api.fabric.microsoft.com/v1",
            "https://user@api.fabric.microsoft.com/v1",
            "https://api.fabric.microsoft.com@evil.com/v1",
            "https://api.fabric.microsoft.com:8443/v1",
            "https://api.fabric.microsoft.com:/v1",
            "https://api.fabric.microsoft.com\\@evil.com/v1",
            "https://api.fabric.microsoft.com./v1",
            "//api.fabric.microsoft.com/v1",
            "/v1/workspaces",
            "",
            "https://api.fabric.microsoft.com /v1",
        ] {
            assert!(!is_trusted_api_url(bad), "{bad}");
        }
    }

    #[test]
    fn base_prefix_needs_a_boundary() {
        assert!(is_under_base(
            "https://fake.test/v1/x",
            "https://fake.test/v1"
        ));
        assert!(is_under_base(
            "https://fake.test/v1?a=1",
            "https://fake.test/v1/"
        ));
        assert!(!is_under_base(
            "https://fake.test/v10/x",
            "https://fake.test/v1"
        ));
        assert!(!is_under_base(
            "https://fake.test.evil.com/x",
            "https://fake.test"
        ));
    }

    #[test]
    fn classify_maps_statuses() {
        assert_eq!(classify(&reply(200, "")), Ok(()));
        assert_eq!(classify(&reply(202, "")), Ok(()));
        let body = r#"{"errorCode":"TokenExpired","message":"Token expired","requestId":"r-1"}"#;
        assert_eq!(
            classify(&reply(401, body)),
            Err(ApiError::Unauthorized {
                message: "Token expired".into(),
                request_id: Some("r-1".into())
            })
        );
        assert_eq!(
            classify(&reply(403, "")),
            Err(ApiError::Forbidden {
                message: "HTTP 403".into(),
                request_id: None
            })
        );
        assert_eq!(
            classify(&reply_h(
                404,
                &[("RequestId", "hdr-id")],
                r#"{"message":"gone"}"#
            )),
            Err(ApiError::NotFound {
                message: "gone".into(),
                request_id: Some("hdr-id".into())
            })
        );
        assert_eq!(
            classify(&reply_h(
                429,
                &[("retry-after", " 17 ")],
                r#"{"message":"slow down"}"#
            )),
            Err(ApiError::Throttled {
                retry_after_secs: Some(17),
                message: "slow down".into()
            })
        );
        assert_eq!(
            classify(&reply(430, "not json")),
            Err(ApiError::Throttled {
                retry_after_secs: None,
                message: "HTTP 430".into()
            })
        );
        assert_eq!(
            classify(&reply(500, r#"{"errorCode":"Boom","message":"bad"}"#)),
            Err(ApiError::Http {
                status: 500,
                error_code: Some("Boom".into()),
                message: "bad".into(),
                request_id: None
            })
        );
    }

    #[test]
    fn classify_detects_unsupported_operations() {
        for code in [
            "OperationNotSupportedForItem",
            "UnsupportedItemType",
            "ItemDefinitionNotSupported",
            "FeatureNotSupported",
        ] {
            let body = format!(r#"{{"errorCode":"{code}","message":"nope"}}"#);
            assert_eq!(
                classify(&reply(400, &body)),
                Err(ApiError::Unsupported {
                    error_code: code.into(),
                    message: "nope".into()
                })
            );
        }
        assert!(matches!(
            classify(&reply(400, r#"{"errorCode":"InvalidInput","message":"x"}"#)),
            Err(ApiError::Http { status: 400, .. })
        ));
        assert!(matches!(
            classify(&reply(
                400,
                r#"{"error":{"code":"OperationNotSupportedForItem","message":"m"}}"#
            )),
            Err(ApiError::Unsupported { .. })
        ));
    }

    #[test]
    fn parses_workspace_page_with_environment() {
        let body = r#"{"value":[{"id":"w1","displayName":"Sales [Prod]","description":"d","capacityId":"c1"},
            {"id":"w2","displayName":"Scratch"}],"continuationToken":"tok"}"#;
        let page = parse_workspaces_page(body).unwrap();
        assert_eq!(page.items.len(), 2);
        assert_eq!(page.items[0].capacity_id.as_deref(), Some("c1"));
        assert_eq!(
            page.items[0].environment.map(|e| e.environment),
            Some(crate::model::Environment::Prod)
        );
        assert_eq!(page.items[1].environment, None);
        assert_eq!(page.items[1].description, None);
        assert_eq!(page.continuation_token.as_deref(), Some("tok"));
        assert_eq!(page.continuation_uri, None);
    }

    #[test]
    fn rejects_malformed_pages() {
        assert!(matches!(
            parse_workspaces_page("nope"),
            Err(ApiError::InvalidResponse(_))
        ));
        assert!(matches!(
            parse_workspaces_page("{}"),
            Err(ApiError::InvalidResponse(_))
        ));
        assert!(matches!(
            parse_workspaces_page(r#"{"value":[{"displayName":"x"}]}"#),
            Err(ApiError::InvalidResponse(_))
        ));
    }

    #[test]
    fn parses_items_with_workspace_fallback() {
        let body = r#"{"value":[{"id":"i1","type":"Lakehouse","displayName":"LH","workspaceId":"other"},
            {"id":"i2","type":"Reflex","displayName":"R","folderId":"f1"}],"continuationToken":""}"#;
        let page = parse_items_page(body, "ws-1").unwrap();
        assert_eq!(page.items[0].key.workspace_id, "other");
        assert_eq!(page.items[0].item_type, crate::model::ItemType::Lakehouse);
        assert_eq!(
            page.items[1].key,
            ResourceKey {
                workspace_id: "ws-1".into(),
                item_id: "i2".into()
            }
        );
        assert_eq!(
            page.items[1].item_type,
            crate::model::ItemType::Other("Reflex".into())
        );
        assert_eq!(page.items[1].folder_id.as_deref(), Some("f1"));
        assert_eq!(page.continuation_token, None);
    }

    #[test]
    fn parses_job_instances() {
        let body = r#"{"value":[
            {"id":"j1","itemId":"item-1","jobType":"Pipeline","invokeType":"Manual","status":"Failed",
             "failureReason":{"errorCode":"E1","message":"broke"},"rootActivityId":"ra",
             "startTimeUtc":"2024-06-21T08:33:07.0533333","endTimeUtc":"2024-06-21T08:35:00Z"},
            {"id":"j2","jobType":"Pipeline","invokeType":"Scheduled","status":"InProgress",
             "failureReason":null,"startTimeUtc":null}]}"#;
        let page = parse_job_instances_page(body, &key()).unwrap();
        let j1 = &page.items[0];
        assert_eq!(j1.item, key());
        assert_eq!(j1.failure_code.as_deref(), Some("E1"));
        assert_eq!(j1.failure_message.as_deref(), Some("broke"));
        assert_eq!(j1.root_activity_id.as_deref(), Some("ra"));
        assert_eq!(
            j1.start.unwrap().to_rfc3339(),
            "2024-06-21T08:33:07.053333300+00:00"
        );
        assert_eq!(j1.end.unwrap().to_rfc3339(), "2024-06-21T08:35:00+00:00");
        let j2 = &page.items[1];
        assert_eq!(j2.item.item_id, "item-1");
        assert_eq!(
            (j2.start, j2.end, j2.failure_code.clone()),
            (None, None, None)
        );
    }

    #[test]
    fn follows_continuation_token_and_uri() {
        let transport = FakeTransport::new(vec![
            reply(200, &ws_page(&["a"], r#","continuationToken":"t 1/+""#)),
            reply(
                200,
                &ws_page(
                    &["b"],
                    &format!(r#","continuationUri":"{BASE}/workspaces?continuationToken=t2""#),
                ),
            ),
            reply(200, &ws_page(&["c"], "")),
        ]);
        let sleeper = FakeSleeper::default();
        let client = FabricClient::new(&transport, &sleeper, TOKEN);
        let listing = run(client.list_workspaces()).unwrap();
        assert!(listing.complete);
        let ids: Vec<_> = listing.items.iter().map(|w| w.id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "c"]);
        assert_eq!(
            transport.urls(),
            [
                format!("{BASE}/workspaces"),
                format!("{BASE}/workspaces?continuationToken=t%201%2F%2B"),
                format!("{BASE}/workspaces?continuationToken=t2"),
            ]
        );
        assert!(
            transport
                .sent
                .borrow()
                .iter()
                .all(|(r, t)| r.method == Method::Get && t == TOKEN)
        );
    }

    #[test]
    fn page_budget_reports_partial() {
        let transport = FakeTransport::new(vec![
            reply(200, &ws_page(&["a"], r#","continuationToken":"t1""#)),
            reply(200, &ws_page(&["b"], r#","continuationToken":"t2""#)),
            reply(200, &ws_page(&["c"], "")),
        ]);
        let sleeper = FakeSleeper::default();
        let mut client = FabricClient::new(&transport, &sleeper, TOKEN);
        client.limits.max_pages = 2;
        let listing = run(client.list_workspaces()).unwrap();
        assert!(!listing.complete);
        assert_eq!(listing.items.len(), 2);
        assert_eq!(transport.sent.borrow().len(), 2);
    }

    #[test]
    fn untrusted_continuation_uri_is_never_sent() {
        let transport = FakeTransport::new(vec![
            reply(
                200,
                &ws_page(
                    &["a"],
                    r#","continuationUri":"https://api.fabric.microsoft.com.evil.com/v1/workspaces""#,
                ),
            ),
            reply(200, &ws_page(&["b"], "")),
        ]);
        let sleeper = FakeSleeper::default();
        let client = FabricClient::new(&transport, &sleeper, TOKEN);
        let err = run(client.list_workspaces()).unwrap_err();
        assert!(matches!(err, ApiError::UntrustedUrl(_)));
        assert_no_token(&err);
        assert_eq!(transport.sent.borrow().len(), 1);
    }

    #[test]
    fn listing_surfaces_http_errors() {
        let transport = FakeTransport::new(vec![reply_h(
            429,
            &[("Retry-After", "9")],
            r#"{"errorCode":"RequestBlocked","message":"throttled"}"#,
        )]);
        let sleeper = FakeSleeper::default();
        let client = FabricClient::new(&transport, &sleeper, TOKEN);
        assert_eq!(
            run(client.list_items("ws 1")).unwrap_err(),
            ApiError::Throttled {
                retry_after_secs: Some(9),
                message: "throttled".into()
            }
        );
        assert_eq!(
            transport.urls(),
            [format!("{BASE}/workspaces/ws%201/items")]
        );
    }

    #[test]
    fn transport_errors_never_echo_the_token() {
        let transport = FakeTransport::default();
        transport
            .replies
            .borrow_mut()
            .push_back(Err(format!("bad header Bearer {TOKEN}")));
        let sleeper = FakeSleeper::default();
        let client = FabricClient::new(&transport, &sleeper, TOKEN);
        let err = run(client.list_workspaces()).unwrap_err();
        assert!(matches!(err, ApiError::Transport(_)));
        assert_no_token(&err);
    }

    #[test]
    fn inventory_records_failed_workspaces() {
        let transport = FakeTransport::new(vec![reply(200, &ws_page(&["w1", "w2"], ""))]);
        transport.route("/workspaces/w1/items", vec![reply(200, &items_page("i1"))]);
        transport.route(
            "/workspaces/w2/items",
            vec![reply(
                403,
                r#"{"errorCode":"InsufficientPrivileges","message":"no access"}"#,
            )],
        );
        let sleeper = FakeSleeper::default();
        let client = FabricClient::new(&transport, &sleeper, TOKEN);
        let now = chrono::DateTime::parse_from_rfc3339("2026-01-02T03:04:05Z")
            .unwrap()
            .to_utc();
        let inv = run(client.load_inventory(now)).unwrap();
        assert_eq!(inv.workspaces.len(), 2);
        assert_eq!(inv.items.len(), 1);
        assert_eq!(inv.items[0].key.workspace_id, "w1");
        assert_eq!(inv.failed_workspaces.len(), 1);
        assert_eq!(inv.failed_workspaces[0].id, "w2");
        assert_eq!(
            inv.failed_workspaces[0].name,
            inv.workspaces[1].display_name
        );
        assert!(inv.failed_workspaces[0].reason.contains("no access"));
        assert_eq!(
            inv.failed_workspaces[0].kind,
            crate::model::ListingFailure::NoAccess
        );
        assert_eq!(inv.failed_workspaces[0].code.as_deref(), Some("HTTP 403"));
        assert!(!inv.complete);
        assert_eq!(inv.source, crate::model::FactSource::FabricRest);
        assert_eq!(inv.observed_at, now);
    }

    #[test]
    fn inventory_is_complete_when_everything_lists() {
        let transport = FakeTransport::new(vec![
            reply(200, &ws_page(&["w1"], "")),
            reply(200, r#"{"value":[]}"#),
        ]);
        let sleeper = FakeSleeper::default();
        let client = FabricClient::new(&transport, &sleeper, TOKEN);
        let inv = run(client.load_inventory(chrono::Utc::now())).unwrap();
        assert!(inv.complete);
        assert!(inv.failed_workspaces.is_empty());
    }

    fn items_page(id: &str) -> String {
        format!(r#"{{"value":[{{"id":"{id}","type":"Notebook","displayName":"NB"}}]}}"#)
    }

    #[test]
    fn inventory_waits_out_throttled_listings_and_keeps_workspace_order() {
        // Both the workspace listing and one item listing are throttled once.
        let transport = FakeTransport::new(vec![
            reply_h(429, &[("Retry-After", "3")], ""),
            reply(200, &ws_page(&["w1", "w2"], "")),
        ]);
        transport.route(
            "/workspaces/w1/items",
            vec![
                reply_h(429, &[("Retry-After", "45")], ""),
                reply(200, &items_page("i1")),
            ],
        );
        transport.route("/workspaces/w2/items", vec![reply(200, &items_page("i2"))]);
        let sleeper = FakeSleeper::default();
        let client = FabricClient::new(&transport, &sleeper, TOKEN);
        let inv = run(client.load_inventory(chrono::Utc::now())).unwrap();
        assert!(inv.complete);
        assert!(inv.failed_workspaces.is_empty());
        // w1 finished last, yet its items still come first.
        let ids: Vec<_> = inv.items.iter().map(|i| i.key.item_id.as_str()).collect();
        assert_eq!(ids, ["i1", "i2"]);
        // The 45 s Retry-After is honoured, not cut to the 30 s poll clamp.
        assert_eq!(*sleeper.slept.borrow(), [3, 45]);
    }

    #[test]
    fn inventory_stops_asking_when_throttling_persists() {
        let transport = FakeTransport::new(vec![reply(200, &ws_page(&["w1", "w2", "w3"], ""))]);
        transport.route(
            "/workspaces/w1/items",
            vec![reply_h(
                429,
                &[("Retry-After", "300")],
                r#"{"message":"slow down"}"#,
            )],
        );
        transport.route("/workspaces/w2/items", vec![reply(200, &items_page("i2"))]);
        transport.route("/workspaces/w3/items", vec![reply(200, &items_page("i3"))]);
        let sleeper = FakeSleeper::default();
        let mut client = FabricClient::new(&transport, &sleeper, TOKEN);
        client.limits.inventory_concurrency = 1;
        let inv = run(client.load_inventory(chrono::Utc::now())).unwrap();
        assert!(!inv.complete);
        assert!(inv.items.is_empty());
        // The workspaces never asked for are reported, not sent into the
        // same refusal and not silently missing.
        let failed: Vec<_> = inv
            .failed_workspaces
            .iter()
            .map(|f| (f.id.as_str(), f.kind))
            .collect();
        let throttled = crate::model::ListingFailure::Throttled;
        assert_eq!(
            failed,
            [("w1", throttled), ("w2", throttled), ("w3", throttled)]
        );
        assert!(inv.failed_workspaces[2].reason.contains("slow down"));
        let urls = transport.urls();
        assert!(
            !urls
                .iter()
                .any(|u| u.contains("/w2/") || u.contains("/w3/"))
        );
        // One try and three retries, each waiting the ceiling, not 300 s.
        assert_eq!(urls.len(), 1 + 4);
        assert_eq!(*sleeper.slept.borrow(), [120, 120, 120]);
    }

    const DEF_BODY: &str = r#"{"definition":{"parts":[{"path":"a.json","payload":"e30=","payloadType":"InlineBase64"}]}}"#;

    /// Answers each request after yielding once, so several can be in flight
    /// at the same time, and records the most that ever were.
    #[derive(Default)]
    struct YieldingTransport {
        replies: RefCell<VecDeque<HttpReply>>,
        sent: RefCell<Vec<String>>,
        in_flight: std::cell::Cell<usize>,
        most_in_flight: std::cell::Cell<usize>,
    }

    #[async_trait::async_trait(?Send)]
    impl FabricTransport for YieldingTransport {
        async fn send(&self, req: &HttpRequest, _bearer: &str) -> Result<HttpReply, String> {
            self.sent.borrow_mut().push(req.url.clone());
            self.in_flight.set(self.in_flight.get() + 1);
            self.most_in_flight
                .set(self.most_in_flight.get().max(self.in_flight.get()));
            tokio::task::yield_now().await;
            self.in_flight.set(self.in_flight.get() - 1);
            self.replies
                .borrow_mut()
                .pop_front()
                .ok_or_else(|| "no scripted reply".to_string())
        }
    }

    fn keys(n: usize) -> Vec<ResourceKey> {
        (0..n)
            .map(|i| ResourceKey {
                workspace_id: "ws-1".into(),
                item_id: format!("item-{i}"),
            })
            .collect()
    }

    #[test]
    fn definitions_are_read_several_at_a_time_up_to_the_limit() {
        let transport = YieldingTransport {
            replies: RefCell::new((0..7).map(|_| reply(200, DEF_BODY)).collect()),
            ..Default::default()
        };
        let sleeper = FakeSleeper::default();
        let client = FabricClient::new(&transport, &sleeper, TOKEN);
        let wanted = keys(7);
        let mut reported = Vec::new();
        let results = run(client.get_definitions(&wanted, 3, |k, r| {
            assert!(r.is_ok());
            reported.push(k.clone());
        }));
        assert_eq!(results.len(), 7);
        assert!(results.iter().all(|(_, r)| r.is_ok()));
        assert_eq!(reported.len(), 7, "every read is reported as it finishes");
        let mut got: Vec<_> = results.into_iter().map(|(k, _)| k).collect();
        got.sort_by(|a, b| a.item_id.cmp(&b.item_id));
        assert_eq!(got, wanted);
        assert_eq!(
            transport.most_in_flight.get(),
            3,
            "never more than the limit"
        );
    }

    #[test]
    fn throttling_stops_new_definition_reads() {
        let transport = YieldingTransport {
            replies: RefCell::new(
                vec![
                    reply_h(429, &[("Retry-After", "30")], ""),
                    reply(200, DEF_BODY),
                    reply(200, DEF_BODY),
                ]
                .into(),
            ),
            ..Default::default()
        };
        let sleeper = FakeSleeper::default();
        let mut client = FabricClient::new(&transport, &sleeper, TOKEN);
        // With its retries used up, a throttled read ends the sweep.
        client.limits.max_throttle_retries = 0;
        let results = run(client.get_definitions(&keys(5), 2, |_, _| {}));
        assert_eq!(
            transport.sent.borrow().len(),
            2,
            "no read starts after a 429"
        );
        assert_eq!(results.len(), 2, "reads already running still finish");
        assert!(
            results
                .iter()
                .any(|(_, r)| matches!(r, Err(ApiError::Throttled { .. })))
        );
    }

    #[test]
    fn activity_runs_are_queried_for_the_run_window() {
        let body = r#"[{"activityName":"Build Gold","activityType":"TridentNotebook","status":"Succeeded","input":{"notebookId":"nb-1"},"output":{}},{"status":"Succeeded"}]"#;
        let transport = FakeTransport::new(vec![reply(200, body)]);
        let sleeper = FakeSleeper::default();
        let client = FabricClient::new(&transport, &sleeper, TOKEN);
        let at = chrono::DateTime::parse_from_rfc3339("2026-12-09T10:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let job = JobInstance {
            id: "job-1".into(),
            item: key(),
            job_type: "Pipeline".into(),
            invoke_type: "Manual".into(),
            status: JobStatus::Completed,
            failure_code: None,
            failure_message: None,
            root_activity_id: None,
            start: Some(at),
            end: Some(at + chrono::Duration::minutes(3)),
        };
        let acts = run(client.query_activity_runs(&job)).unwrap();
        assert_eq!(acts.len(), 1, "an activity without a name is dropped");
        assert_eq!(acts[0].name, "Build Gold");
        assert!(acts[0].succeeded());
        let sent = transport.sent.borrow();
        assert_eq!(sent[0].0.method, Method::Post);
        assert_eq!(
            sent[0].0.url,
            format!("{BASE}/workspaces/ws-1/datapipelines/pipelineruns/job-1/queryactivityruns")
        );
        let sent_body: serde_json::Value =
            serde_json::from_str(sent[0].0.body.as_deref().unwrap()).unwrap();
        assert_eq!(sent_body["lastUpdatedAfter"], "2026-12-08T10:00:00Z");
        assert_eq!(sent_body["lastUpdatedBefore"], "2026-12-10T10:03:00Z");
    }

    #[test]
    fn activity_runs_accept_a_value_wrapper_and_reject_other_shapes() {
        let wrapped = parse_activity_runs(r#"{"value":[{"activityName":"x"}]}"#).unwrap();
        assert_eq!(wrapped.len(), 1);
        assert!(parse_activity_runs(r#"{"error":"x"}"#).is_err());
    }

    #[test]
    fn definition_200_returns_body() {
        let transport = FakeTransport::new(vec![reply(200, DEF_BODY)]);
        let sleeper = FakeSleeper::default();
        let client = FabricClient::new(&transport, &sleeper, TOKEN);
        let def = run(client.get_definition(&key())).unwrap();
        assert_eq!(def.parts.len(), 1);
        let sent = transport.sent.borrow();
        assert_eq!(sent[0].0.method, Method::Post);
        assert_eq!(
            sent[0].0.url,
            format!("{BASE}/workspaces/ws-1/items/item-1/getDefinition")
        );
    }

    #[test]
    fn definition_long_running_operation_succeeds() {
        let op = format!("{BASE}/operations/op-1");
        let transport = FakeTransport::new(vec![
            reply_h(
                202,
                &[
                    ("Location", &op),
                    ("x-ms-operation-id", "op-1"),
                    ("Retry-After", "3"),
                ],
                "",
            ),
            reply_h(200, &[("Retry-After", "100")], r#"{"status":"Running"}"#),
            reply(200, r#"{"status":"Succeeded"}"#),
            reply(200, DEF_BODY),
        ]);
        let sleeper = FakeSleeper::default();
        let client = FabricClient::new(&transport, &sleeper, TOKEN);
        let def = run(client.get_definition(&key())).unwrap();
        assert_eq!(def.parts[0].path, "a.json");
        assert_eq!(*sleeper.slept.borrow(), [3, 30]);
        let urls = transport.urls();
        assert_eq!(urls[1..], [op.clone(), op.clone(), format!("{op}/result")]);
    }

    #[test]
    fn definition_long_running_operation_fails() {
        let op = format!("{BASE}/operations/op-1");
        let transport = FakeTransport::new(vec![
            reply_h(202, &[("Location", &op)], ""),
            reply(200, r#"{"status":"NotStarted"}"#),
            reply(
                200,
                r#"{"status":"Failed","error":{"errorCode":"X","message":"definition too big","moreDetails":[{"message":"Rows were\r\ndetected. The executed script:\r\nIF 1"}]}}"#,
            ),
        ]);
        let sleeper = FakeSleeper::default();
        let client = FabricClient::new(&transport, &sleeper, TOKEN);
        assert_eq!(
            run(client.get_definition(&key())).unwrap_err(),
            ApiError::OperationFailed {
                message: "definition too big\nRows were detected.".into()
            }
        );
        assert_eq!(*sleeper.slept.borrow(), [2, 2]);
    }

    #[test]
    fn definition_poll_budget_keeps_operation_id() {
        let op = format!("{BASE}/operations/op-9");
        let transport = FakeTransport::new(vec![
            reply_h(202, &[("location", &op), ("X-Ms-Operation-Id", "op-9")], ""),
            reply(200, r#"{"status":"Running"}"#),
            reply(200, r#"{"status":"Running"}"#),
            reply(200, r#"{"status":"Succeeded"}"#),
        ]);
        let sleeper = FakeSleeper::default();
        let mut client = FabricClient::new(&transport, &sleeper, TOKEN);
        client.limits.max_operation_polls = 2;
        assert_eq!(
            run(client.get_definition(&key())).unwrap_err(),
            ApiError::OperationPending {
                operation_id: Some("op-9".into())
            }
        );
        assert_eq!(transport.sent.borrow().len(), 3);
    }

    #[test]
    fn untrusted_location_is_never_polled() {
        let transport = FakeTransport::new(vec![
            reply_h(
                202,
                &[("Location", "https://evil.example/operations/1")],
                "",
            ),
            reply(200, r#"{"status":"Succeeded"}"#),
        ]);
        let sleeper = FakeSleeper::default();
        let client = FabricClient::new(&transport, &sleeper, TOKEN);
        let err = run(client.get_definition(&key())).unwrap_err();
        assert!(matches!(err, ApiError::UntrustedUrl(_)));
        assert_no_token(&err);
        assert_eq!(transport.sent.borrow().len(), 1);
        assert!(sleeper.slept.borrow().is_empty());
    }

    // What a real tenant returned for a notebook's getDefinition (2026-12-09).
    const PBI_OP: &str = "https://wabi-paas-1-scus-redirect.analysis.windows.net/v1/operations/3cd0fdd8-b2de-476f-8945-34b1cacbe7fa";

    #[test]
    fn power_bi_backend_operation_is_polled_on_the_fabric_api() {
        let transport = FakeTransport::new(vec![
            reply_h(202, &[("Location", PBI_OP), ("Retry-After", "1")], ""),
            reply(200, r#"{"status":"Succeeded"}"#),
            reply(200, DEF_BODY),
        ]);
        let sleeper = FakeSleeper::default();
        let client = FabricClient::new(&transport, &sleeper, TOKEN);
        let def = run(client.get_definition(&key())).unwrap();
        assert_eq!(def.parts[0].path, "a.json");
        let op = format!("{BASE}/operations/3cd0fdd8-b2de-476f-8945-34b1cacbe7fa");
        let urls = transport.urls();
        assert_eq!(urls[1..], [op.clone(), format!("{op}/result")]);
        assert!(urls.iter().all(|u| !u.contains("analysis.windows.net")));
    }

    #[test]
    fn power_bi_operation_id_accepts_only_the_backend_operation_shape() {
        let id = "3cd0fdd8-b2de-476f-8945-34b1cacbe7fa";
        for ok in [
            PBI_OP.to_string(),
            format!("https://WABI-west-europe-redirect.Analysis.Windows.Net/v1/operations/{id}"),
            format!("https://api.analysis.windows.net:443/v1/operations/{id}?x=1"),
        ] {
            assert_eq!(power_bi_operation_id(&ok), Some(id), "{ok}");
        }
        for bad in [
            format!("http://wabi.analysis.windows.net/v1/operations/{id}"),
            format!("https://analysis.windows.net/v1/operations/{id}"),
            format!("https://wabi.analysis.windows.net.evil.com/v1/operations/{id}"),
            format!("https://evilanalysis.windows.net/v1/operations/{id}"),
            format!("https://user@wabi.analysis.windows.net/v1/operations/{id}"),
            format!("https://wabi.analysis.windows.net:8443/v1/operations/{id}"),
            format!("https://wabi.analysis.windows.net/v1/operations/{id}/result"),
            format!("https://wabi.analysis.windows.net/v1/operations/{id}#frag"),
            format!("https://wabi.analysis.windows.net/v1/other/{id}"),
            "https://wabi.analysis.windows.net/v1/operations/not-a-uuid".to_string(),
            format!("https://wabi..analysis.windows.net/v1/operations/{id}"),
            format!("https://-wabi.analysis.windows.net/v1/operations/{id}"),
            format!("https://wabi.analysis.windows.net\\@evil.com/v1/operations/{id}"),
            format!("https://evil.example/v1/operations/{id}"),
        ] {
            assert_eq!(power_bi_operation_id(&bad), None, "{bad}");
        }
    }

    #[test]
    fn definition_202_without_location_is_invalid() {
        let transport = FakeTransport::new(vec![reply(202, "")]);
        let sleeper = FakeSleeper::default();
        let client = FabricClient::new(&transport, &sleeper, TOKEN);
        assert!(matches!(
            run(client.get_definition(&key())),
            Err(ApiError::InvalidResponse(_))
        ));
    }

    #[test]
    fn definition_unsupported_item() {
        let transport = FakeTransport::new(vec![reply(
            400,
            r#"{"errorCode":"OperationNotSupportedForItem","message":"Warehouse has no definition"}"#,
        )]);
        let sleeper = FakeSleeper::default();
        let client = FabricClient::new(&transport, &sleeper, TOKEN);
        assert!(matches!(
            run(client.get_definition(&key())),
            Err(ApiError::Unsupported { .. })
        ));
    }

    #[test]
    fn result_url_keeps_query() {
        assert_eq!(
            operation_result_url("https://h/ops/1"),
            "https://h/ops/1/result"
        );
        assert_eq!(
            operation_result_url("https://h/ops/1/"),
            "https://h/ops/1/result"
        );
        assert_eq!(
            operation_result_url("https://h/ops/1?a=b"),
            "https://h/ops/1/result?a=b"
        );
    }

    #[test]
    fn job_instances_use_item_url() {
        let transport = FakeTransport::new(vec![reply(200, r#"{"value":[]}"#)]);
        let sleeper = FakeSleeper::default();
        let client = FabricClient::new(&transport, &sleeper, TOKEN);
        let listing = run(client.list_job_instances(&key())).unwrap();
        assert!(listing.complete && listing.items.is_empty());
        assert_eq!(
            transport.urls(),
            [format!(
                "{BASE}/workspaces/ws-1/items/item-1/jobs/instances"
            )]
        );
    }

    #[test]
    fn inventory_lists_several_workspaces_at_a_time() {
        let mut replies = vec![reply(
            200,
            &ws_page(&["w1", "w2", "w3", "w4", "w5", "w6"], ""),
        )];
        replies.extend((0..6).map(|_| reply(200, r#"{"value":[]}"#)));
        let transport = YieldingTransport {
            replies: RefCell::new(replies.into()),
            ..Default::default()
        };
        let sleeper = FakeSleeper::default();
        let client = FabricClient::new(&transport, &sleeper, TOKEN);
        let inv = run(client.load_inventory(chrono::Utc::now())).unwrap();
        assert!(inv.complete);
        assert_eq!(transport.sent.borrow().len(), 7);
        assert_eq!(
            transport.most_in_flight.get(),
            client.limits.inventory_concurrency
        );
    }

    #[test]
    fn throttled_and_failing_status_polls_do_not_lose_the_operation() {
        let op = format!("{BASE}/operations/op-9");
        let transport = FakeTransport::new(vec![
            reply_h(202, &[("Location", &op), ("Retry-After", "5")], ""),
            reply_h(429, &[("Retry-After", "50")], ""),
            reply(503, "busy"),
            reply(200, r#"{"status":"Running"}"#),
            reply(200, r#"{"status":"Succeeded"}"#),
            reply_h(429, &[("Retry-After", "7")], ""),
            reply(200, DEF_BODY),
        ]);
        let sleeper = FakeSleeper::default();
        let client = FabricClient::new(&transport, &sleeper, TOKEN);
        let def = run(client.get_definition(&key())).unwrap();
        assert_eq!(def.parts[0].path, "a.json");
        // The 429 waits its own Retry-After; the 503 and the plain status
        // reply wait the default; the throttled result read waits again.
        assert_eq!(*sleeper.slept.borrow(), [5, 50, 2, 2, 7]);
        let urls = transport.urls();
        assert_eq!(
            urls.iter()
                .filter(|u| u.ends_with("/getDefinition"))
                .count(),
            1,
            "the operation is never started twice"
        );
        assert_eq!(urls.last(), Some(&format!("{op}/result")));
    }

    #[test]
    fn status_polls_that_keep_failing_end_as_pending_and_other_errors_still_fail() {
        let op = format!("{BASE}/operations/op-1");
        let accepted = || {
            reply_h(
                202,
                &[("Location", op.as_str()), ("x-ms-operation-id", "op-1")],
                "",
            )
        };
        let transport = FakeTransport::new(vec![accepted()]);
        transport.route("/operations/", vec![reply(503, "")]);
        let sleeper = FakeSleeper::default();
        let mut client = FabricClient::new(&transport, &sleeper, TOKEN);
        client.limits.max_operation_polls = 3;
        assert_eq!(
            run(client.get_definition(&key())).unwrap_err(),
            ApiError::OperationPending {
                operation_id: Some("op-1".into())
            }
        );
        assert_eq!(transport.urls().len(), 1 + 3, "the poll budget still holds");

        let transport = FakeTransport::new(vec![accepted(), reply(403, "")]);
        let client = FabricClient::new(&transport, &sleeper, TOKEN);
        assert!(matches!(
            run(client.get_definition(&key())),
            Err(ApiError::Forbidden { .. })
        ));
    }

    #[test]
    fn a_throttled_definition_read_is_sent_again_after_its_retry_after() {
        let transport = FakeTransport::new(vec![
            reply_h(429, &[("Retry-After", "40")], ""),
            reply(200, DEF_BODY),
        ]);
        let sleeper = FakeSleeper::default();
        let client = FabricClient::new(&transport, &sleeper, TOKEN);
        assert!(run(client.get_definition(&key())).is_ok());
        assert_eq!(*sleeper.slept.borrow(), [40]);
        assert_eq!(transport.urls().len(), 2);

        // Still throttled after the retries: the error is reported.
        let transport = FakeTransport::always(reply_h(429, &[("Retry-After", "1")], ""));
        let client = FabricClient::new(&transport, &sleeper, TOKEN);
        assert!(matches!(
            run(client.get_definition(&key())),
            Err(ApiError::Throttled { .. })
        ));
        assert_eq!(
            transport.urls().len(),
            1 + client.limits.max_throttle_retries
        );
    }

    #[test]
    fn throttle_waits_honour_retry_after_past_the_poll_clamp() {
        let transport = FakeTransport::default();
        let sleeper = FakeSleeper::default();
        let client = FabricClient::new(&transport, &sleeper, TOKEN);
        assert_eq!(client.throttle_wait(Some(60)), 60);
        assert_eq!(client.throttle_wait(Some(3600)), 120);
        assert_eq!(client.throttle_wait(None), 2);
        assert_eq!(client.throttle_waits(), (2, 120));
        // Poll intervals of a long-running operation keep the 30 s clamp.
        assert_eq!(
            client.retry_after(&reply_h(202, &[("Retry-After", "60")], "")),
            30
        );
    }

    #[test]
    fn a_reply_over_the_size_limit_is_refused_and_the_transport_is_told_the_limit() {
        let transport = FakeTransport::always(reply(200, &ws_page(&["w1", "w2"], "")));
        let sleeper = FakeSleeper::default();
        let mut client = FabricClient::new(&transport, &sleeper, TOKEN);
        assert!(run(client.list_workspaces()).is_ok());
        assert_eq!(
            transport.requests()[0].max_body_bytes,
            ClientLimits::default().max_body_bytes
        );
        client.limits.max_body_bytes = 16;
        let err = run(client.list_workspaces()).unwrap_err();
        assert!(
            matches!(&err, ApiError::InvalidResponse(m) if m.contains("16 byte limit")),
            "{err:?}"
        );
        assert_eq!(transport.requests()[1].max_body_bytes, 16);
    }

    #[test]
    fn https_authority_gives_the_host_and_refuses_what_a_token_must_not_follow() {
        assert_eq!(
            https_authority("https://a.example/x?y=1"),
            Some(("a.example", "/x?y=1"))
        );
        assert_eq!(
            https_authority("HTTPS://A.example:443"),
            Some(("A.example", ""))
        );
        for bad in [
            "http://a.example/",
            "https://user@a.example/",
            "https://a.example@evil.example/",
            "https://a.example:8443/",
            "https://a.example:/",
            "https://a.example?x=1",
            "https://a.example#x",
            "https://a.example\\@evil.example/",
            "https://a.example /",
            "https://a.example\n.evil.example/",
            "//a.example/",
            "a.example/x",
            "",
        ] {
            assert_eq!(https_authority(bad), None, "{bad}");
        }
    }
}
