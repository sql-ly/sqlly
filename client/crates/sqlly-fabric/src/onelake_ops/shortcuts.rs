//! Shortcuts: where they point, who pays, whose identity reads, and whether
//! a read works. Access is never assumed: a shortcut is "not tested" until
//! this account tried it.
//!
//! - <https://learn.microsoft.com/en-us/rest/api/fabric/core/onelake-shortcuts/list-shortcuts>
//! - <https://learn.microsoft.com/en-us/fabric/onelake/onelake-shortcut-security>
//! - <https://learn.microsoft.com/en-us/fabric/onelake/onelake-consumption>

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;

use super::browse::browse_page;
use crate::model::ResourceKey;
use crate::onelake::{OneLakeClient, OneLakeTransport};
use crate::rest::{
    ApiError, FabricClient, FabricTransport, Listing, Page, Sleeper, json_str, non_empty,
};

pub const DOCS_SHORTCUTS: &str =
    "https://learn.microsoft.com/en-us/fabric/onelake/onelake-shortcuts";
pub const DOCS_SHORTCUT_SECURITY: &str =
    "https://learn.microsoft.com/en-us/fabric/onelake/onelake-shortcut-security";

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub enum ShortcutTarget {
    /// Another item in OneLake. `connection_id` is set when the read is done
    /// with a stored connection, as for another tenant.
    OneLake {
        workspace_id: String,
        item_id: String,
        path: String,
        connection_id: Option<String>,
    },
    /// Outside OneLake. `kind` is the service's own word.
    External {
        kind: String,
        location: String,
        path: String,
        connection_id: Option<String>,
    },
    /// The service named the kind and left the target out, as it does when
    /// this account may not see it.
    Hidden { kind: String },
}

/// Who pays when a shortcut is used.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum ShortcutBilling {
    /// Storage: the capacity that holds the data. Reads: the capacity of the
    /// workspace the shortcut is in.
    OtherItem,
    /// The target is in the same workspace, so one capacity pays both.
    SameWorkspace,
    /// Storage and reads: the outside provider, at its own rates.
    OutsideProvider,
    Unknown,
}

/// Whose permission the target checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum ShortcutIdentity {
    /// The account that reads. SQL endpoints and Direct Lake over SQL use
    /// the item owner's instead.
    Reader,
    /// The account stored in the shortcut's connection.
    Connection,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ShortcutInfo {
    pub name: String,
    /// The folder it is in, `Tables/dbo`.
    pub path: String,
    pub target: ShortcutTarget,
    /// It converts the target's files to a Delta table.
    pub is_transform: bool,
}

impl ShortcutInfo {
    /// Its own path inside the item.
    pub fn full_path(&self) -> String {
        format!("{}/{}", self.path.trim_matches('/'), self.name)
            .trim_matches('/')
            .to_string()
    }

    pub fn billing(&self, home: &ResourceKey) -> ShortcutBilling {
        match &self.target {
            ShortcutTarget::OneLake { workspace_id, .. }
                if workspace_id.eq_ignore_ascii_case(&home.workspace_id) =>
            {
                ShortcutBilling::SameWorkspace
            }
            ShortcutTarget::OneLake { .. } => ShortcutBilling::OtherItem,
            ShortcutTarget::External { .. } => ShortcutBilling::OutsideProvider,
            ShortcutTarget::Hidden { .. } => ShortcutBilling::Unknown,
        }
    }

    pub fn identity(&self) -> ShortcutIdentity {
        match &self.target {
            ShortcutTarget::OneLake {
                connection_id: None,
                ..
            } => ShortcutIdentity::Reader,
            ShortcutTarget::OneLake { .. } | ShortcutTarget::External { .. } => {
                ShortcutIdentity::Connection
            }
            ShortcutTarget::Hidden { .. } => ShortcutIdentity::Unknown,
        }
    }

    /// The target as one line. IDs stay IDs: names need a lookup that may
    /// not be allowed.
    pub fn target_text(&self) -> String {
        match &self.target {
            ShortcutTarget::OneLake {
                workspace_id,
                item_id,
                path,
                ..
            } => format!("{workspace_id}/{item_id}/{path}"),
            ShortcutTarget::External { location, path, .. } => {
                let path = path.trim_start_matches('/');
                if path.is_empty() {
                    location.clone()
                } else {
                    format!("{}/{path}", location.trim_end_matches('/'))
                }
            }
            ShortcutTarget::Hidden { .. } => String::new(),
        }
    }

    pub fn kind(&self) -> &str {
        match &self.target {
            ShortcutTarget::OneLake { .. } => "OneLake",
            ShortcutTarget::External { kind, .. } | ShortcutTarget::Hidden { kind } => kind,
        }
    }
}

/// A location without the parts of a URL that can hold a secret.
fn without_secrets(location: &str) -> String {
    let plain = location.split(['?', '#']).next().unwrap_or_default();
    match plain.split_once("://") {
        Some((scheme, rest)) => {
            let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
            let host = host.rsplit('@').next().unwrap_or(host);
            if path.is_empty() {
                format!("{scheme}://{host}")
            } else {
                format!("{scheme}://{host}/{path}")
            }
        }
        None => plain.to_string(),
    }
}

fn parse_target(target: Option<&Value>) -> ShortcutTarget {
    let Some(target) = target.filter(|t| t.is_object()) else {
        return ShortcutTarget::Hidden {
            kind: String::new(),
        };
    };
    // The details are under a key named after the type, in camel case.
    let detail = target
        .as_object()
        .into_iter()
        .flatten()
        .find(|(k, v)| k.as_str() != "type" && v.is_object());
    let kind = non_empty(json_str(target, "type"))
        .or_else(|| detail.map(|(k, _)| k.clone()))
        .unwrap_or_default();
    let Some((_, d)) = detail else {
        return ShortcutTarget::Hidden { kind };
    };
    let text = |key: &str| json_str(d, key).unwrap_or_default();
    let connection_id = non_empty(json_str(d, "connectionId"));
    if kind.eq_ignore_ascii_case("OneLake") {
        return ShortcutTarget::OneLake {
            workspace_id: text("workspaceId"),
            item_id: text("itemId"),
            path: text("path"),
            connection_id,
        };
    }
    let location = [
        "location",
        "environmentDomain",
        "siteUrl",
        "providerTenantId",
    ]
    .into_iter()
    .find_map(|k| non_empty(json_str(d, k)))
    .unwrap_or_default();
    let mut path = ["subpath", "deltaLakeFolder", "path"]
        .into_iter()
        .find_map(|k| non_empty(json_str(d, k)))
        .unwrap_or_default();
    let bucket = text("bucket");
    if !bucket.is_empty() {
        path = format!("{bucket}/{}", path.trim_start_matches('/'));
    }
    ShortcutTarget::External {
        kind,
        location: without_secrets(&location),
        path: path.split('?').next().unwrap_or_default().to_string(),
        connection_id,
    }
}

pub fn parse_shortcut_infos(body: &str) -> Result<Page<ShortcutInfo>, ApiError> {
    crate::rest::parse_page(body, |v| {
        Ok(ShortcutInfo {
            name: crate::rest::required_str(v, "name")?,
            path: json_str(v, "path").unwrap_or_default(),
            target: parse_target(v.get("target")),
            is_transform: v
                .get("isShortcutTransform")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })
    })
}

impl<T: FabricTransport + ?Sized, S: Sleeper + ?Sized> FabricClient<'_, T, S> {
    pub async fn list_shortcut_infos(
        &self,
        item: &ResourceKey,
    ) -> Result<Listing<ShortcutInfo>, ApiError> {
        let url = format!("{}/shortcuts", self.item_url(item));
        self.list_paged(url, parse_shortcut_infos).await
    }
}

/// What trying to read a shortcut showed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadOutcome {
    /// Its folder was listed. A file in it may still be refused.
    Listed { empty: bool },
    /// The target said no.
    Denied(ApiError),
    /// The target is not there any more.
    TargetMissing(ApiError),
    /// The test itself did not get an answer about access.
    Inconclusive(ApiError),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadTest {
    pub outcome: ReadOutcome,
    pub at: DateTime<Utc>,
}

/// Lists one entry of the shortcut's folder with the caller's own account.
pub async fn test_read<T: OneLakeTransport + ?Sized>(
    client: &OneLakeClient<'_, T>,
    shortcut: &ShortcutInfo,
    now: DateTime<Utc>,
) -> ReadTest {
    let outcome = match browse_page(client, &shortcut.full_path(), 1, None).await {
        Ok(page) => ReadOutcome::Listed {
            empty: page.entries.is_empty() && page.next.is_none(),
        },
        Err(e @ (ApiError::Forbidden { .. } | ApiError::Unauthorized { .. })) => {
            ReadOutcome::Denied(e)
        }
        Err(e @ ApiError::NotFound { .. }) => ReadOutcome::TargetMissing(e),
        Err(e) => ReadOutcome::Inconclusive(e),
    };
    ReadTest { outcome, at: now }
}

#[cfg(test)]
mod tests {
    use super::super::testing::{FakeStorage, ok, with_status};
    use super::*;
    use crate::test_support::run;

    const BODY: &str = r#"{"value":[
      {"path":"Tables","name":"orders","target":{"type":"OneLake","oneLake":{"workspaceId":"WS2","itemId":"L2","path":"Tables/orders"}}},
      {"path":"/Files/ext/","name":"s3","target":{"type":"S3Compatible","s3Compatible":{"location":"https://user:pw@s3.example?sig=SECRET","bucket":"b","subpath":"/x?sig=SECRET","connectionId":"c1"}},"isShortcutTransform":true},
      {"path":"Files","name":"partner","target":{"type":"OneLake","oneLake":{"workspaceId":"far","itemId":"L","path":"Files","connectionId":"c2"}}},
      {"path":"Files","name":"sp","target":{"type":"OneDriveSharePoint","oneDriveSharePoint":{"siteUrl":"https://t.sharepoint.com/sites/a","subpath":"docs","connectionId":"c3"}}},
      {"path":"Files","name":"secret","target":{"type":"AdlsGen2"}},
      {"path":"Files","name":"bare"}
    ]}"#;

    fn home() -> ResourceKey {
        ResourceKey {
            workspace_id: "ws1".into(),
            item_id: "l1".into(),
        }
    }

    #[test]
    fn each_target_says_who_pays_and_whose_identity_reads() {
        let list = parse_shortcut_infos(BODY).unwrap().items;
        let seen: Vec<_> = list
            .iter()
            .map(|s| (s.name.as_str(), s.billing(&home()), s.identity()))
            .collect();
        use ShortcutBilling::*;
        use ShortcutIdentity as I;
        assert_eq!(
            seen,
            [
                ("orders", OtherItem, I::Reader),
                ("s3", OutsideProvider, I::Connection),
                ("partner", OtherItem, I::Connection),
                ("sp", OutsideProvider, I::Connection),
                ("secret", Unknown, I::Unknown),
                ("bare", Unknown, I::Unknown),
            ]
        );
        assert_eq!(list[1].full_path(), "Files/ext/s3");
        assert!(list[1].is_transform);
        assert_eq!(list[4].kind(), "AdlsGen2");
    }

    #[test]
    fn a_target_never_shows_a_signature_or_a_password() {
        let list = parse_shortcut_infos(BODY).unwrap().items;
        assert_eq!(list[1].target_text(), "https://s3.example/b/x");
        assert!(!format!("{list:?}").contains("SECRET"));
    }

    #[test]
    fn access_is_what_the_read_said() {
        let list = parse_shortcut_infos(BODY).unwrap().items;
        let try_with = |reply| {
            let t = FakeStorage::new(vec![reply]);
            let client = OneLakeClient::new(&t, "tok", home());
            let got = run(test_read(&client, &list[0], DateTime::default())).outcome;
            assert!(t.urls.borrow()[0].contains("directory=l1/Tables/orders&maxResults=1"));
            got
        };
        assert_eq!(
            try_with(ok(r#"{"paths":[]}"#)),
            ReadOutcome::Listed { empty: true }
        );
        assert!(matches!(
            try_with(with_status(403, &[], "")),
            ReadOutcome::Denied(_)
        ));
        assert!(matches!(
            try_with(with_status(404, &[], "")),
            ReadOutcome::TargetMissing(_)
        ));
        assert!(matches!(
            try_with(with_status(503, &[], "")),
            ReadOutcome::Inconclusive(_)
        ));
    }
}
