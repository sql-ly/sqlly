use std::fmt;

use serde::{Deserialize, Serialize};

use crate::error::{LanceError, Result};

/// Object stores the pinned Lance SDK can read through its built-in providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObjectStoreProvider {
    /// Amazon S3 and S3-compatible services (MinIO, R2, Ceph, ...).
    S3,
    /// Azure Blob Storage / ADLS Gen2.
    Azure,
    /// Google Cloud Storage.
    Gcs,
}

impl fmt::Display for ObjectStoreProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::S3 => "Amazon S3 or S3-compatible storage",
            Self::Azure => "Azure Blob Storage",
            Self::Gcs => "Google Cloud Storage",
        })
    }
}

/// A validated, normalized non-local Lance location. Never carries
/// credentials: user info, query strings and fragments are rejected.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum RemoteLocation {
    /// `s3://bucket/prefix`, `az://container/prefix`, `abfss://...`,
    /// `gs://bucket/prefix`: a raw `.lance` dataset or a LanceDB directory.
    ObjectStore {
        provider: ObjectStoreProvider,
        /// Normalized URI handed to the SDK.
        uri: String,
        /// Bucket or container name.
        bucket: String,
    },
    /// `db://name`: a managed LanceDB (Cloud / Enterprise) database.
    Managed { uri: String, database: String },
}

impl RemoteLocation {
    pub fn uri(&self) -> &str {
        match self {
            Self::ObjectStore { uri, .. } | Self::Managed { uri, .. } => uri,
        }
    }

    pub fn is_managed(&self) -> bool {
        matches!(self, Self::Managed { .. })
    }

    pub fn provider(&self) -> Option<ObjectStoreProvider> {
        match self {
            Self::ObjectStore { provider, .. } => Some(*provider),
            Self::Managed { .. } => None,
        }
    }

    /// Whether the last path segment names a raw `.lance` dataset.
    pub fn names_raw_dataset(&self) -> bool {
        self.raw_table_name().is_some()
    }

    /// The dataset name a raw `.lance` location exposes as its single table.
    pub(crate) fn raw_table_name(&self) -> Option<String> {
        let Self::ObjectStore { uri, .. } = self else {
            return None;
        };
        if uri.matches('/').count() < 3 {
            return None;
        }
        let segment = uri.rsplit('/').next()?;
        let stem = segment.get(..segment.len().checked_sub(".lance".len())?)?;
        (!stem.is_empty() && segment.to_ascii_lowercase().ends_with(".lance"))
            .then(|| stem.to_owned())
    }
}

impl fmt::Display for RemoteLocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.uri())
    }
}

/// Whether `input` starts with a scheme this module owns (`s3://`, `az://`,
/// `abfss://`, `gs://`, `gcs://`, `db://`, ...). Lets callers route a
/// location to [`parse_remote_uri`] instead of the local-path validator.
pub fn is_remote_uri(input: &str) -> bool {
    input
        .trim()
        .split_once("://")
        .is_some_and(|(scheme, _)| scheme_kind(&scheme.to_ascii_lowercase()).is_some())
}

enum SchemeKind {
    Store(ObjectStoreProvider, &'static str),
    Managed,
    Unsupported(&'static str),
}

fn scheme_kind(scheme: &str) -> Option<SchemeKind> {
    Some(match scheme {
        "s3" => SchemeKind::Store(ObjectStoreProvider::S3, "s3"),
        "s3a" | "s3n" => SchemeKind::Unsupported(
            "Hadoop-style s3a:// and s3n:// URIs are not read by the Lance SDK; use s3://",
        ),
        "s3+ddb" => SchemeKind::Unsupported(
            "s3+ddb:// selects a DynamoDB commit store, which only matters for writes and is not enabled; use s3:// to read the dataset",
        ),
        "az" | "azure" => SchemeKind::Store(ObjectStoreProvider::Azure, "az"),
        "abfss" => SchemeKind::Store(ObjectStoreProvider::Azure, "abfss"),
        "abfs" | "wasb" | "wasbs" | "adl" => SchemeKind::Unsupported(
            "this Azure URI form is not read by the Lance SDK; use az://container/path or abfss://container@account.dfs.core.windows.net/path",
        ),
        "gs" | "gcs" => SchemeKind::Store(ObjectStoreProvider::Gcs, "gs"),
        "db" => SchemeKind::Managed,
        _ => return None,
    })
}

fn invalid(reason: impl Into<String>) -> LanceError {
    LanceError::invalid_input("remote location", reason)
}

/// Parse and normalize an object-store or managed LanceDB URI.
///
/// Normalization lowercases the scheme, maps aliases (`gcs://` → `gs://`,
/// `azure://` → `az://`), collapses repeated slashes and drops trailing
/// slashes. Anything that could carry a secret (user info, query string,
/// fragment) is rejected without echoing the offending text.
pub fn parse_remote_uri(input: &str) -> Result<RemoteLocation> {
    let input = input.trim();
    if input.is_empty() {
        return Err(invalid("the location is empty"));
    }
    if input.chars().any(|c| c.is_control()) {
        return Err(invalid("the location contains control characters"));
    }
    let Some((scheme, rest)) = input.split_once("://") else {
        return Err(invalid(
            "expected a URI such as s3://bucket/path, az://container/path, gs://bucket/path or db://database",
        ));
    };
    let scheme = scheme.to_ascii_lowercase();
    let kind = scheme_kind(&scheme).ok_or_else(|| {
        invalid(format!(
            "unsupported scheme `{}`; expected s3, az, abfss, gs or db",
            truncate_for_message(&scheme)
        ))
    })?;
    if rest.contains('?') {
        return Err(invalid(
            "query strings are not accepted in a location (they can carry signed tokens); enter credentials in the connection's sign-in settings",
        ));
    }
    if rest.contains('#') {
        return Err(invalid("fragments are not accepted in a location"));
    }
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    match kind {
        SchemeKind::Unsupported(reason) => Err(invalid(reason)),
        SchemeKind::Managed => parse_managed(authority, path),
        SchemeKind::Store(provider, canonical) => parse_store(provider, canonical, authority, path),
    }
}

fn parse_managed(authority: &str, path: &str) -> Result<RemoteLocation> {
    if authority.contains('@') {
        return Err(invalid(
            "managed LanceDB locations cannot embed credentials; enter the API key in the connection's sign-in settings",
        ));
    }
    if !path.trim_matches('/').is_empty() {
        return Err(invalid(
            "a managed LanceDB location names one database (db://database); tables are listed after connecting",
        ));
    }
    // `db://` with no name addresses an Enterprise storage root and is only
    // valid together with a host override (checked with the options).
    if authority.len() > 128
        || !authority
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(invalid(
            "a managed LanceDB database name may contain only letters, digits, '-', '_' and '.'",
        ));
    }
    Ok(RemoteLocation::Managed {
        uri: format!("db://{authority}"),
        database: authority.to_owned(),
    })
}

fn parse_store(
    provider: ObjectStoreProvider,
    canonical_scheme: &str,
    authority: &str,
    path: &str,
) -> Result<RemoteLocation> {
    let (bucket, account_host) = match (provider, canonical_scheme) {
        // abfss://container@account.dfs.core.windows.net/path names the
        // container in the user-info position; that is not a credential.
        (ObjectStoreProvider::Azure, "abfss") => match authority.split_once('@') {
            Some((container, host)) if !host.contains('@') && !container.contains(':') => {
                validate_host(host)?;
                (container, Some(host))
            }
            _ => {
                return Err(invalid(
                    "an abfss:// location must look like abfss://container@account.dfs.core.windows.net/path",
                ));
            }
        },
        _ => {
            if authority.contains('@') || authority.contains(':') {
                return Err(invalid(
                    "object-store locations cannot embed credentials or ports; enter credentials and custom endpoints in the connection's settings",
                ));
            }
            (authority, None)
        }
    };
    validate_bucket(provider, bucket)?;
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    for segment in &segments {
        if *segment == "." || *segment == ".." {
            return Err(invalid("`.` and `..` path segments are not allowed"));
        }
    }
    let mut uri = match account_host {
        Some(host) => format!(
            "{canonical_scheme}://{bucket}@{}",
            host.to_ascii_lowercase()
        ),
        None => format!("{canonical_scheme}://{bucket}"),
    };
    for segment in &segments {
        uri.push('/');
        uri.push_str(segment);
    }
    Ok(RemoteLocation::ObjectStore {
        provider,
        uri,
        bucket: bucket.to_owned(),
    })
}

fn validate_host(host: &str) -> Result<()> {
    if host.is_empty()
        || !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.'))
    {
        return Err(invalid("the storage account host is not a valid DNS name"));
    }
    Ok(())
}

fn validate_bucket(provider: ObjectStoreProvider, bucket: &str) -> Result<()> {
    let noun = match provider {
        ObjectStoreProvider::Azure => "container",
        _ => "bucket",
    };
    if bucket.is_empty() {
        return Err(invalid(format!("the location needs a {noun} name")));
    }
    let max = match provider {
        // GCS allows up to 222 characters when the name contains dots.
        ObjectStoreProvider::Gcs if bucket.contains('.') => 222,
        _ => 63,
    };
    if bucket.len() < 3 || bucket.len() > max {
        return Err(invalid(format!(
            "the {noun} name must be between 3 and {max} characters"
        )));
    }
    let allowed = |c: char| match provider {
        ObjectStoreProvider::S3 => {
            c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '.'
        }
        ObjectStoreProvider::Azure => c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-',
        ObjectStoreProvider::Gcs => {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.')
        }
    };
    if !bucket.chars().all(allowed) {
        return Err(invalid(format!(
            "the {noun} name may contain only lowercase letters, digits and the separators the provider allows"
        )));
    }
    let first = bucket.chars().next().unwrap_or('-');
    let last = bucket.chars().last().unwrap_or('-');
    if !first.is_ascii_alphanumeric() || !last.is_ascii_alphanumeric() {
        return Err(invalid(format!(
            "the {noun} name must start and end with a letter or digit"
        )));
    }
    Ok(())
}

fn truncate_for_message(value: &str) -> String {
    value.chars().take(16).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(input: &str) -> (ObjectStoreProvider, String) {
        match parse_remote_uri(input).unwrap() {
            RemoteLocation::ObjectStore { provider, uri, .. } => (provider, uri),
            other => panic!("expected object store, got {other:?}"),
        }
    }

    #[test]
    fn normalizes_schemes_aliases_and_slashes() {
        assert_eq!(
            store("  S3://my-bucket//data//vectors.lance/  "),
            (
                ObjectStoreProvider::S3,
                "s3://my-bucket/data/vectors.lance".to_owned()
            )
        );
        assert_eq!(
            store("gcs://my_bucket.example/db").1,
            "gs://my_bucket.example/db"
        );
        assert_eq!(store("azure://container1/db").1, "az://container1/db");
        assert_eq!(
            store("abfss://data@Acct.dfs.core.windows.net/x/t.lance").1,
            "abfss://data@acct.dfs.core.windows.net/x/t.lance"
        );
        assert_eq!(store("s3://bucket").1, "s3://bucket");
    }

    #[test]
    fn managed_locations_name_one_database() {
        assert_eq!(
            parse_remote_uri("DB://my-db").unwrap(),
            RemoteLocation::Managed {
                uri: "db://my-db".into(),
                database: "my-db".into()
            }
        );
        assert_eq!(parse_remote_uri("db://").unwrap().uri(), "db://");
        assert!(parse_remote_uri("db://my-db/table").is_err());
        assert!(parse_remote_uri("db://bad name").is_err());
    }

    #[test]
    fn rejects_credentials_queries_and_bad_names_without_echoing_secrets() {
        for input in [
            "s3://AKIAEXAMPLE:SuperSecret@bucket/t.lance",
            "s3://bucket/t.lance?X-Amz-Signature=SuperSecret",
            "az://container/db?sig=SuperSecret&se=2030",
            "db://key:SuperSecret@mydb",
            "gs://bucket/t.lance#SuperSecret",
        ] {
            let error = parse_remote_uri(input).unwrap_err().to_string();
            assert!(!error.contains("SuperSecret"), "{error}");
        }
        for input in [
            "",
            "s3://",
            "s3://ab/t.lance",
            "s3://Upper/t.lance",
            "s3://-bucket/t.lance",
            "s3://bucket/../t.lance",
            "s3a://bucket/t.lance",
            "s3+ddb://bucket/t.lance",
            "wasbs://c@a.blob.core.windows.net/x",
            "ftp://host/x",
            "/local/path.lance",
            "s3://bucket:9000/t.lance",
            "abfss://container/x",
        ] {
            assert!(parse_remote_uri(input).is_err(), "{input}");
        }
    }

    #[test]
    fn detects_raw_datasets_and_routes_remote_schemes() {
        let raw = parse_remote_uri("s3://bucket/a/Vectors.LANCE").unwrap();
        assert!(raw.names_raw_dataset());
        assert_eq!(raw.raw_table_name().as_deref(), Some("Vectors"));
        let db = parse_remote_uri("gs://bucket/a/db").unwrap();
        assert!(!db.names_raw_dataset());
        assert_eq!(db.raw_table_name(), None);
        let bucket_named_lance = parse_remote_uri("s3://bucket.lance").unwrap();
        assert!(!bucket_named_lance.names_raw_dataset());
        assert_eq!(bucket_named_lance.raw_table_name(), None);
        let empty_stem = parse_remote_uri("s3://bucket/.lance").unwrap();
        assert!(!empty_stem.names_raw_dataset());
        assert_eq!(empty_stem.raw_table_name(), None);
        assert!(is_remote_uri("S3://bucket/x"));
        assert!(is_remote_uri("db://x"));
        assert!(!is_remote_uri("/tmp/x.lance"));
        assert!(!is_remote_uri(r"C:\data\x.lance"));
    }
}
