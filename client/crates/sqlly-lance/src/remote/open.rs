use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use lance::dataset::builder::DatasetBuilder;
use lancedb::remote::{ClientConfig, TlsConfig};
use tokio_util::sync::CancellationToken;

use super::options::{
    ManagedHostPolicy, ManagedOptions, ObjectStoreCredentials, ObjectStoreOptions,
};
use super::redact::{Redactor, error_chain};
use super::{
    ManagedServerInfo, RemoteConnectionInfo, RemoteFailure, RemoteLocation, RemoteVerification,
    capabilities, classify,
};
use crate::adapter::{Inner, LanceAdapter};
use crate::error::{LanceError, Result};
use crate::model::{
    BackendKind, Capability, CapabilityKind, CapabilityState, ConnectionInfo, ConnectionKind,
};
use crate::stream::cancellable;

/// How to reach a remote location.
#[derive(Clone, Debug)]
pub enum RemoteAccess {
    ObjectStore(ObjectStoreOptions),
    Managed(ManagedOptions),
}

/// Everything needed to open a cloud or managed connection read-only.
#[derive(Clone, Debug)]
pub struct RemoteOpenRequest {
    pub location: RemoteLocation,
    /// `Auto` picks a raw dataset for `.lance` locations and a LanceDB
    /// directory otherwise. Ignored for managed locations.
    pub kind: ConnectionKind,
    pub access: RemoteAccess,
}

fn remote_error(
    redactor: &Redactor,
    operation: &'static str,
    error: &(dyn std::error::Error + 'static),
    status: Option<u16>,
) -> LanceError {
    let message = redactor.redact(&error_chain(error));
    LanceError::Remote {
        operation,
        failure: classify(&message, status),
        message,
    }
}

fn lancedb_status(error: &lancedb::Error) -> Option<u16> {
    error.status_code().map(|code| code.as_u16())
}

impl LanceAdapter {
    /// Open an object-store dataset/directory or a managed LanceDB database
    /// read-only, verify access with one bounded listing, and negotiate the
    /// connection's capabilities. Cancellable at every network step.
    pub async fn open_remote(
        request: RemoteOpenRequest,
        cancellation: &CancellationToken,
    ) -> Result<Self> {
        match &request.access {
            RemoteAccess::ObjectStore(options) => {
                open_object_store(&request.location, request.kind, options, cancellation).await
            }
            RemoteAccess::Managed(options) => {
                open_managed(
                    &request.location,
                    options,
                    ManagedHostPolicy::HttpsOnly,
                    cancellation,
                )
                .await
            }
        }
    }

    /// Test support only, compiled for this crate's tests and the
    /// `loopback-http-tests` feature its own dev-dependency turns on: open a
    /// managed `db://` request whose host override is a plain-HTTP loopback
    /// URL, such as the open-source LanceDB REST server started by a test.
    /// Saved profiles go through [`LanceAdapter::open_remote`], which keeps
    /// managed hosts HTTPS-only.
    #[cfg(any(test, feature = "loopback-http-tests"))]
    #[doc(hidden)]
    pub async fn open_managed_over_loopback_http_for_tests(
        request: RemoteOpenRequest,
        cancellation: &CancellationToken,
    ) -> Result<Self> {
        let RemoteAccess::Managed(options) = &request.access else {
            return Err(LanceError::invalid_input(
                "remote access",
                "the loopback test path is for managed LanceDB only",
            ));
        };
        open_managed(
            &request.location,
            options,
            ManagedHostPolicy::AllowLoopbackHttp,
            cancellation,
        )
        .await
    }

    /// `error` as one line with this connection's secrets, signed-URL
    /// tokens and auth headers removed: safe for the UI, logs and history.
    pub fn describe_error(&self, error: &LanceError) -> String {
        let chain = error_chain(error);
        match &self.redactor {
            Some(redactor) => redactor.redact(&chain),
            None => super::redact_text(&chain),
        }
    }
}

async fn open_object_store(
    location: &RemoteLocation,
    kind: ConnectionKind,
    options: &ObjectStoreOptions,
    cancellation: &CancellationToken,
) -> Result<LanceAdapter> {
    let (storage, redactor, principal) = if matches!(
        options.credentials,
        ObjectStoreCredentials::GcsServiceAccountFile { .. }
    ) {
        let options = options.clone();
        let location = location.clone();
        cancellable(
            async move {
                tokio::task::spawn_blocking(move || options.build(&location))
                    .await
                    .map_err(|error| {
                        LanceError::invalid_input(
                            "service account file",
                            format!("service-account key read task failed: {error}"),
                        )
                    })?
            },
            cancellation,
        )
        .await?
    } else {
        options.build(location)?
    };
    let backend = match kind {
        ConnectionKind::Auto if location.names_raw_dataset() => BackendKind::RawLance,
        ConnectionKind::Auto | ConnectionKind::EmbeddedLanceDb => BackendKind::EmbeddedLanceDb,
        ConnectionKind::RawLance => BackendKind::RawLance,
    };
    let uri = location.uri().to_owned();
    let inner = match backend {
        BackendKind::RawLance => {
            let table_name = location.raw_table_name().ok_or_else(|| {
                LanceError::invalid_input(
                    "remote location",
                    "a raw Lance dataset location must end in a <name>.lance directory",
                )
            })?;
            let builder = DatasetBuilder::from_uri(&uri).with_storage_options(storage.0);
            let dataset = cancellable(
                async {
                    builder
                        .load()
                        .await
                        .map_err(|error| remote_error(&redactor, "open dataset", &error, None))
                },
                cancellation,
            )
            .await?;
            Inner::Raw {
                dataset: Arc::new(Mutex::new(dataset)),
                table_name,
                pinned_version: false,
            }
        }
        BackendKind::EmbeddedLanceDb => {
            let builder = lancedb::connect(&uri).storage_options(storage.0);
            let connection = cancellable(
                async {
                    builder.execute().await.map_err(|error| {
                        let status = lancedb_status(&error);
                        remote_error(&redactor, "connect to LanceDB directory", &error, status)
                    })
                },
                cancellation,
            )
            .await?;
            Inner::Embedded { connection }
        }
    };
    let mut adapter = LanceAdapter {
        inner,
        info: ConnectionInfo {
            backend,
            path: PathBuf::from(&uri),
            remote: Some(RemoteConnectionInfo {
                location: location.clone(),
                region: options
                    .region
                    .clone()
                    .filter(|value| !value.trim().is_empty()),
                endpoint: options
                    .endpoint
                    .clone()
                    .filter(|value| !value.trim().is_empty()),
                principal,
                server: None,
                verification: RemoteVerification::Verified,
            }),
        },
        capabilities: capabilities::object_store(backend),
        redactor: Some(redactor),
        mutations: None,
        catalog_previews: Arc::new(crate::ddl::CatalogPreviewStore::default()),
    };
    if backend == BackendKind::EmbeddedLanceDb {
        // Listing is the first call that touches the bucket for a LanceDB
        // directory; an access problem must fail the open, not show zero tables.
        adapter.probe_listing(cancellation, true).await?;
    }
    Ok(adapter)
}

async fn open_managed(
    location: &RemoteLocation,
    options: &ManagedOptions,
    host_policy: ManagedHostPolicy,
    cancellation: &CancellationToken,
) -> Result<LanceAdapter> {
    let RemoteLocation::Managed { uri, database } = location else {
        return Err(LanceError::invalid_input(
            "remote location",
            "managed LanceDB settings require a db:// location",
        ));
    };
    let (host_override, redactor, principal) = options.validate_with(host_policy)?;
    if database.is_empty() && host_override.is_none() {
        return Err(LanceError::invalid_input(
            "remote location",
            "db:// without a database name needs an Enterprise host override",
        ));
    }
    let mut config = ClientConfig {
        user_agent: concat!("SQLLY-Lance-Studio/", env!("CARGO_PKG_VERSION")).to_owned(),
        ..ClientConfig::default()
    };
    if let Some(timeout) = options.timeout {
        config.timeout_config.connect_timeout = Some(timeout);
    }
    let tls = &options.tls;
    if tls.ca_file.is_some() || tls.client_cert_file.is_some() || tls.client_key_file.is_some() {
        let to_utf8 = |label: &'static str, value: &Option<PathBuf>| -> Result<Option<String>> {
            value
                .as_ref()
                .map(|path| {
                    path.to_str()
                        .map(ToOwned::to_owned)
                        .ok_or_else(|| LanceError::InvalidPath {
                            path: path.clone(),
                            reason: format!("{label} path is not valid UTF-8"),
                        })
                })
                .transpose()
        };
        config.tls_config = Some(TlsConfig {
            cert_file: to_utf8("TLS client certificate", &tls.client_cert_file)?,
            key_file: to_utf8("TLS client key", &tls.client_key_file)?,
            ssl_ca_cert: to_utf8("TLS CA certificate", &tls.ca_file)?,
            // Never disabled: a custom CA adds trust, it does not skip checks.
            assert_hostname: true,
        });
    }
    let mut builder = lancedb::connect(uri)
        .api_key(options.api_key.expose())
        .region(options.region.trim())
        .client_config(config);
    if let Some(host) = &host_override {
        builder = builder.host_override(host);
    }
    let connection = cancellable(
        async {
            builder.execute().await.map_err(|error| {
                let status = lancedb_status(&error);
                remote_error(&redactor, "connect to managed LanceDB", &error, status)
            })
        },
        cancellation,
    )
    .await?;
    let server = match cancellable(
        async {
            connection.server_info().await.map_err(|error| {
                let status = lancedb_status(&error);
                remote_error(&redactor, "read server info", &error, status)
            })
        },
        cancellation,
    )
    .await
    {
        Ok(info) => Some(ManagedServerInfo {
            lance_version: info.lance_version,
            lancedb_version: info.lancedb_version,
            release: info.query_node.map(|node| node.release),
        }),
        Err(LanceError::Cancelled) => return Err(LanceError::Cancelled),
        Err(LanceError::Remote {
            failure: RemoteFailure::Authentication,
            operation,
            message,
        }) => {
            return Err(LanceError::Remote {
                operation,
                failure: RemoteFailure::Authentication,
                message,
            });
        }
        // Older or locked-down deployments may not answer; that is not fatal.
        Err(_) => None,
    };
    let mut adapter = LanceAdapter {
        inner: Inner::Embedded { connection },
        info: ConnectionInfo {
            backend: BackendKind::EmbeddedLanceDb,
            path: PathBuf::from(uri),
            remote: Some(RemoteConnectionInfo {
                location: location.clone(),
                region: Some(options.region.trim().to_owned()),
                endpoint: host_override,
                principal,
                server,
                verification: RemoteVerification::Preview {
                    reason: super::MANAGED_PREVIEW_REASON.to_owned(),
                },
            }),
        },
        capabilities: capabilities::managed(),
        redactor: Some(redactor),
        mutations: None,
        catalog_previews: Arc::new(crate::ddl::CatalogPreviewStore::default()),
    };
    adapter.probe_listing(cancellation, false).await?;
    Ok(adapter)
}

impl LanceAdapter {
    /// One bounded `table_names(limit 1)` call. Authentication failures and
    /// (when `required`) every other failure abort; a permission failure on
    /// a managed database is recorded as `PermissionDenied` table discovery
    /// so the UI explains it instead of showing an empty catalog.
    async fn probe_listing(
        &mut self,
        cancellation: &CancellationToken,
        required: bool,
    ) -> Result<()> {
        let Inner::Embedded { connection } = &self.inner else {
            return Ok(());
        };
        let redactor = self.redactor.clone().unwrap_or_default();
        let builder = connection.table_names().limit(1);
        let result = cancellable(
            async {
                builder.execute().await.map_err(|error| {
                    let status = lancedb_status(&error);
                    remote_error(&redactor, "list tables", &error, status)
                })
            },
            cancellation,
        )
        .await;
        match result {
            Ok(_) => Ok(()),
            Err(LanceError::Remote {
                failure: RemoteFailure::PermissionDenied,
                message,
                ..
            }) if !required => {
                self.capabilities.set(
                    CapabilityKind::TableDiscovery,
                    Capability::with_state(
                        CapabilityState::PermissionDenied,
                        Some(format!(
                            "this API key may not list tables; open a table by name instead ({message})"
                        )),
                    ),
                );
                Ok(())
            }
            Err(error) => Err(error),
        }
    }
}
