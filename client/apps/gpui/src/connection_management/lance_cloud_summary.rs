//! What a successful cloud Lance connection test reports: who the
//! connection signs in as, where it points, which SDK and server versions
//! answered, and the capability list grouped by state. Data only; every
//! word is localized at render time.

use sqlly_lance::{CapabilityKind, CapabilityState};

use super::lance_cloud_model::LanceSignIn;

/// Secret-free result of a successful connection test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LanceTestSummary {
    pub(crate) sign_in: LanceSignIn,
    /// A non-secret identifier the SDK knows locally (access key id, storage
    /// account, service-account email). `None`: not reported.
    pub(crate) identity: Option<String>,
    pub(crate) region: Option<String>,
    pub(crate) endpoint: Option<String>,
    /// `(lance, lancedb)` a managed deployment reported about itself.
    pub(crate) server_versions: Option<(String, String)>,
    pub(crate) sdk_lance: String,
    pub(crate) sdk_lancedb: Option<String>,
    /// Set for connection types not yet verified end to end.
    pub(crate) preview: bool,
    pub(crate) capabilities: Vec<(CapabilityKind, CapabilityState)>,
}

impl LanceTestSummary {
    /// Read the summary off an open adapter.
    pub(crate) fn from_adapter(adapter: &sqlly_lance::LanceAdapter, sign_in: LanceSignIn) -> Self {
        let info = adapter.info();
        let remote = info.remote.as_ref();
        let capabilities = adapter.capabilities();
        Self {
            sign_in,
            identity: remote.and_then(|remote| remote.principal.identity.clone()),
            region: remote.and_then(|remote| remote.region.clone()),
            endpoint: remote.and_then(|remote| remote.endpoint.clone()),
            server_versions: remote.and_then(|remote| {
                remote
                    .server
                    .as_ref()
                    .map(|server| (server.lance_version.clone(), server.lancedb_version.clone()))
            }),
            sdk_lance: capabilities.sdk.lance.clone(),
            sdk_lancedb: capabilities.sdk.lancedb.clone(),
            preview: remote.is_some_and(|remote| {
                matches!(
                    remote.verification,
                    sqlly_lance::remote::RemoteVerification::Preview { .. }
                )
            }),
            capabilities: capabilities
                .iter()
                .map(|(kind, capability)| (*kind, capability.state))
                .collect(),
        }
    }

    /// Capabilities in `state`, in the adapter's order.
    pub(crate) fn with_state(&self, state: CapabilityState) -> Vec<CapabilityKind> {
        self.capabilities
            .iter()
            .filter(|(_, candidate)| *candidate == state)
            .map(|(kind, _)| *kind)
            .collect()
    }

    /// One labelled line per capability state that has entries, in a fixed
    /// order: available first, then everything that is not.
    pub(crate) fn capability_lines(&self) -> Vec<(CapabilityState, String)> {
        [
            CapabilityState::Supported,
            CapabilityState::Unsupported,
            CapabilityState::PermissionDenied,
            CapabilityState::ServerManaged,
            CapabilityState::Unknown,
        ]
        .into_iter()
        .filter_map(|state| {
            let kinds = self.with_state(state);
            (!kinds.is_empty()).then(|| {
                let names: Vec<String> = kinds.into_iter().map(capability_label).collect();
                (state, names.join(", "))
            })
        })
        .collect()
    }
}

/// Heading for a group of capabilities in one state.
pub(crate) fn capability_state_line(state: CapabilityState, names: &str) -> String {
    crate::localization::format(
        match state {
            CapabilityState::Supported => "lance.cloud_form.capabilities.available",
            CapabilityState::Unsupported => "lance.cloud_form.capabilities.not_available",
            CapabilityState::PermissionDenied => "lance.cloud_form.capabilities.permission_denied",
            CapabilityState::ServerManaged => "lance.cloud_form.capabilities.server_managed",
            CapabilityState::Unknown => "lance.cloud_form.capabilities.unknown",
        },
        &[("capabilities", names)],
    )
}

/// Short name of one capability in the test summary.
pub(crate) fn capability_label(kind: CapabilityKind) -> String {
    crate::localization::text(match kind {
        CapabilityKind::ReadOnly => "lance.cloud_form.capability.read_only",
        CapabilityKind::TableDiscovery => "lance.cloud_form.capability.table_discovery",
        CapabilityKind::SchemaMetadata => "lance.cloud_form.capability.schema_metadata",
        CapabilityKind::BoundedScan => "lance.cloud_form.capability.bounded_scan",
        CapabilityKind::ExactSearch => "lance.cloud_form.capability.exact_search",
        CapabilityKind::ApproximateSearch => "lance.cloud_form.capability.approximate_search",
        CapabilityKind::SqlSelect => "lance.cloud_form.capability.sql_select",
        CapabilityKind::Explain => "lance.cloud_form.capability.explain",
        CapabilityKind::IndexMetadata => "lance.cloud_form.capability.index_metadata",
        CapabilityKind::VersionMetadata => "lance.cloud_form.capability.version_metadata",
        CapabilityKind::Mutations => "lance.cloud_form.capability.mutations",
        CapabilityKind::CloudConnections => "lance.cloud_form.capability.cloud_connections",
        CapabilityKind::ModelInference => "lance.cloud_form.capability.model_inference",
        CapabilityKind::FullTextSearch => "lance.cloud_form.capability.full_text_search",
        CapabilityKind::HybridSearch => "lance.cloud_form.capability.hybrid_search",
        CapabilityKind::Media => "lance.cloud_form.capability.media",
        CapabilityKind::VersionRefs => "lance.cloud_form.capability.version_refs",
        CapabilityKind::RefManagement => "lance.cloud_form.capability.ref_management",
        CapabilityKind::SchemaEvolution => "lance.cloud_form.capability.schema_evolution",
        CapabilityKind::MergeInsert => "lance.cloud_form.capability.merge_insert",
        CapabilityKind::RenameTable => "lance.cloud_form.capability.rename_table",
        CapabilityKind::IndexMaintenance => "lance.cloud_form.capability.index_maintenance",
        CapabilityKind::VersionCleanup => "lance.cloud_form.capability.version_cleanup",
        CapabilityKind::DisposableCopy => "lance.cloud_form.capability.disposable_copy",
    })
}

/// Failure category for a failed cloud connection test; localized at render
/// time so language switches update the headline without re-running the test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FailureKind {
    Credentials,
    Permission,
    NotFound,
    NotSupported,
    Settings,
    Connection,
}

impl FailureKind {
    pub(crate) fn from_error(error: &sqlly_core::StudioError) -> Self {
        use sqlly_core::StudioError;
        match error {
            StudioError::Authentication(_) | StudioError::AuthenticationMessage(_) => {
                Self::Credentials
            }
            StudioError::PermissionDenied(_) | StudioError::PermissionDeniedMessage(_) => {
                Self::Permission
            }
            StudioError::ObjectNotFound(_) => Self::NotFound,
            StudioError::CapabilityNotSupported(_)
            | StudioError::CapabilityNotSupportedMessage(_) => Self::NotSupported,
            StudioError::InvalidProfile(_) | StudioError::InvalidProfileMessage(_) => {
                Self::Settings
            }
            _ => Self::Connection,
        }
    }

    /// Headline for this failure kind; the redacted detail follows it.
    pub(crate) fn headline(self) -> String {
        crate::localization::text(match self {
            Self::Credentials => "lance.cloud_form.test.failed_credentials",
            Self::Permission => "lance.cloud_form.test.failed_permission",
            Self::NotFound => "lance.cloud_form.test.failed_not_found",
            Self::NotSupported => "lance.cloud_form.test.failed_not_supported",
            Self::Settings => "lance.cloud_form.test.failed_settings",
            Self::Connection => "lance.cloud_form.test.failed_connection",
        })
    }
}

/// The `<Code>` and `<Message>` of an S3-style XML error body inside a
/// failed test's detail (S3, MinIO, RustFS, R2 and GCS's XML API all answer
/// this way). `None` when the detail carries no such body.
pub(crate) fn store_error_parts(detail: &str) -> Option<(String, Option<String>)> {
    fn element(text: &str, name: &str) -> Option<String> {
        let open = format!("<{name}>");
        let start = text.find(&open)? + open.len();
        let end = start + text[start..].find(&format!("</{name}>"))?;
        let value = text[start..end].trim();
        (!value.is_empty()).then(|| xml_unescape(value))
    }
    let code = element(detail, "Code")?;
    Some((code, element(detail, "Message")))
}

fn xml_unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// Catalog key for a storage error code SQLLY can explain in plain words.
pub(crate) fn store_error_key(code: &str) -> Option<&'static str> {
    Some(match code {
        "InvalidAccessKeyId" => "lance.cloud_form.test.store_error_invalid_access_key_id",
        "SignatureDoesNotMatch" => "lance.cloud_form.test.store_error_signature_does_not_match",
        "AccessDenied" | "AllAccessDisabled" => "lance.cloud_form.test.store_error_access_denied",
        "NoSuchBucket" => "lance.cloud_form.test.store_error_no_such_bucket",
        "ExpiredToken" | "InvalidToken" | "TokenRefreshRequired" => {
            "lance.cloud_form.test.store_error_expired_token"
        }
        "RequestTimeTooSkewed" => "lance.cloud_form.test.store_error_clock_skew",
        _ => return None,
    })
}

/// A plain sentence for a failed test whose detail is a storage error body:
/// the catalog sentence for a known code, otherwise the code and the
/// service's own message. `None` when the detail is not such a body (it is
/// then shown as is, with nothing to hide behind a disclosure).
pub(crate) fn failure_explanation(detail: &str) -> Option<String> {
    let (code, message) = store_error_parts(detail)?;
    Some(match store_error_key(&code) {
        Some(key) => crate::localization::text(key),
        None => unknown_store_error_text(&code, message.as_deref().unwrap_or_default()),
    })
}

fn unknown_store_error_text(code: &str, message: &str) -> String {
    crate::localization::format(
        "lance.cloud_form.test.store_error_other",
        &[("code", code), ("message", message)],
    )
}

#[cfg(test)]
mod store_error_tests {
    use super::*;

    const INVALID_KEY: &str = "connect to LanceDB directory failed (credentials): Generic S3 error: \
        Error performing list request: Client error with status 403 Forbidden: \
        <?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>InvalidAccessKeyId</Code>\
        <Message>The Access Key Id you provided does not exist in our records.</Message>\
        <Resource>/lance-marketing</Resource><RequestId>1</RequestId></Error>";

    #[test]
    fn s3_xml_error_bodies_are_parsed_into_code_and_message() {
        let (code, message) = store_error_parts(INVALID_KEY).expect("an S3 error body");
        assert_eq!(code, "InvalidAccessKeyId");
        assert_eq!(
            message.as_deref(),
            Some("The Access Key Id you provided does not exist in our records.")
        );
        assert_eq!(store_error_parts("connection refused (os error 61)"), None);
        let (_, escaped) =
            store_error_parts("<Code>X</Code><Message>a &amp; b &lt;c&gt;</Message>").unwrap();
        assert_eq!(escaped.as_deref(), Some("a & b <c>"));
    }

    #[test]
    fn known_codes_become_catalog_sentences_and_others_name_the_code() {
        for (code, key) in [
            (
                "InvalidAccessKeyId",
                "lance.cloud_form.test.store_error_invalid_access_key_id",
            ),
            (
                "SignatureDoesNotMatch",
                "lance.cloud_form.test.store_error_signature_does_not_match",
            ),
            (
                "AccessDenied",
                "lance.cloud_form.test.store_error_access_denied",
            ),
        ] {
            let detail = format!("403 Forbidden: <Error><Code>{code}</Code></Error>");
            assert_eq!(
                failure_explanation(&detail),
                Some(crate::localization::text(key)),
                "{code}"
            );
        }
        let other = failure_explanation("<Code>SlowDown</Code><Message>Reduce your rate</Message>")
            .expect("an explanation");
        assert!(other.contains("SlowDown"), "{other}");
        assert!(other.contains("Reduce your rate"), "{other}");
        assert!(!other.contains('<'), "{other}");
        assert_eq!(failure_explanation("dns error: no such host"), None);
    }
}
