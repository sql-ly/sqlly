//! Where lake data lives: a folder or file on this machine, S3 (or anything
//! that speaks its API), Google Cloud Storage or Azure Storage.
//!
//! An address holds no credential. One that carries a query string or user
//! information (a presigned link, a SAS link) is refused, because addresses
//! are saved and shown.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use sqlly_core::DisplayMessage;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "store", rename_all = "snake_case")]
pub enum Location {
    Local {
        path: PathBuf,
    },
    S3 {
        bucket: String,
        key: String,
    },
    Gcs {
        bucket: String,
        key: String,
    },
    Azure {
        account: String,
        container: String,
        key: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Store {
    Local,
    S3,
    Gcs,
    Azure,
}

fn bad(key: &'static str, english: &str) -> DisplayMessage {
    DisplayMessage::new(key, english)
}

fn not_an_address() -> DisplayMessage {
    bad(
        "workbench.lakehouse.address_unknown",
        "Enter a file or folder path, or an address that starts with s3://, gs:// or abfss://.",
    )
}

/// Letters, digits, dots, dashes and underscores: every bucket, container and
/// account name fits, and nothing in it can change the host of a request.
fn is_name(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

fn name(text: &str) -> Result<String, DisplayMessage> {
    if is_name(text) {
        Ok(text.to_string())
    } else {
        Err(not_an_address())
    }
}

/// The Azure account of `<account>.dfs.core.windows.net` or its blob twin.
fn azure_account(host: &str) -> Option<&str> {
    host.strip_suffix(".dfs.core.windows.net")
        .or_else(|| host.strip_suffix(".blob.core.windows.net"))
        .filter(|account| !account.is_empty() && account.chars().all(|c| c.is_ascii_alphanumeric()))
}

impl Location {
    pub fn parse(text: &str) -> Result<Self, DisplayMessage> {
        let text = text.trim();
        let Some((scheme, rest)) = text.split_once("://") else {
            let path = PathBuf::from(text);
            return if path.is_absolute() {
                Ok(Self::Local { path })
            } else {
                Err(not_an_address())
            };
        };
        if rest.contains('?') || rest.contains('#') || rest.chars().any(char::is_control) {
            return Err(bad(
                "workbench.lakehouse.address_has_secret",
                "Leave out everything after the question mark. Addresses are saved, so a signed link is not accepted. Pick a sign-in instead.",
            ));
        }
        let (host, key) = rest.split_once('/').unwrap_or((rest, ""));
        let key = key.to_string();
        match scheme.to_ascii_lowercase().as_str() {
            "s3" | "s3a" => Ok(Self::S3 {
                bucket: name(host)?,
                key,
            }),
            "gs" | "gcs" => Ok(Self::Gcs {
                bucket: name(host)?,
                key,
            }),
            // abfss://container@account.dfs.core.windows.net/key
            "abfss" | "az" | "azure" if host.contains('@') => {
                let (container, host) = host.split_once('@').ok_or_else(not_an_address)?;
                Ok(Self::Azure {
                    account: azure_account(host).ok_or_else(not_an_address)?.to_string(),
                    container: name(container)?,
                    key,
                })
            }
            // https://account.blob.core.windows.net/container/key
            "abfss" | "az" | "azure" | "https" => {
                let account = azure_account(host).ok_or_else(not_an_address)?;
                let (container, key) = key.split_once('/').unwrap_or((key.as_str(), ""));
                Ok(Self::Azure {
                    account: account.to_string(),
                    container: name(container)?,
                    key: key.to_string(),
                })
            }
            _ => Err(not_an_address()),
        }
    }

    pub fn store(&self) -> Store {
        match self {
            Self::Local { .. } => Store::Local,
            Self::S3 { .. } => Store::S3,
            Self::Gcs { .. } => Store::Gcs,
            Self::Azure { .. } => Store::Azure,
        }
    }

    /// The address DuckDB reads and the user sees. No credential is in it.
    pub fn uri(&self) -> String {
        match self {
            Self::Local { path } => path.to_string_lossy().into_owned(),
            Self::S3 { bucket, key } => format!("s3://{bucket}/{key}"),
            Self::Gcs { bucket, key } => format!("gs://{bucket}/{key}"),
            Self::Azure {
                account,
                container,
                key,
            } => format!("abfss://{container}@{account}.dfs.core.windows.net/{key}"),
        }
    }

    /// The prefixes a secret for this place covers: its bucket or container.
    pub fn scopes(&self) -> Vec<String> {
        match self {
            Self::Local { .. } => Vec::new(),
            Self::S3 { bucket, .. } => vec![format!("s3://{bucket}")],
            Self::Gcs { bucket, .. } => {
                vec![format!("gs://{bucket}"), format!("gcs://{bucket}")]
            }
            Self::Azure {
                account, container, ..
            } => vec![format!(
                "abfss://{container}@{account}.dfs.core.windows.net"
            )],
        }
    }

    /// The same store at another path inside the bucket, or another file.
    pub fn at(&self, path: &str) -> Self {
        let mut other = self.clone();
        match &mut other {
            Self::Local { path: current } => *current = PathBuf::from(path),
            Self::S3 { key, .. } | Self::Gcs { key, .. } | Self::Azure { key, .. } => {
                *key = path.to_string();
            }
        }
        other
    }

    /// The path inside the bucket, or the local path.
    pub fn path(&self) -> String {
        match self {
            Self::Local { path } => path.to_string_lossy().into_owned(),
            Self::S3 { key, .. } | Self::Gcs { key, .. } | Self::Azure { key, .. } => key.clone(),
        }
    }

    /// The last part of the path, for naming a source.
    pub fn leaf(&self) -> String {
        let path = self.path();
        path.trim_end_matches(['/', '\\'])
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or_default()
            .to_string()
    }

    /// `path` as a folder: with a closing slash, unless it is the root.
    pub fn as_folder(&self) -> Self {
        let path = self.path();
        if self.store() == Store::Local || path.is_empty() || path.ends_with('/') {
            self.clone()
        } else {
            self.at(&format!("{path}/"))
        }
    }

    /// The folder above, or `None` at the top of the store.
    pub fn parent(&self) -> Option<Self> {
        if let Self::Local { path } = self {
            return path.parent().map(|up| Self::Local {
                path: up.to_path_buf(),
            });
        }
        let path = self.path();
        let trimmed = path.trim_end_matches('/');
        if trimmed.is_empty() {
            return None;
        }
        Some(self.at(trimmed.rfind('/').map_or("", |at| &trimmed[..=at])))
    }
}

/// How the data at a location is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    Parquet,
    Csv,
    Json,
    Iceberg,
    Delta,
}

impl Format {
    pub const ALL: [Self; 5] = [
        Self::Parquet,
        Self::Iceberg,
        Self::Delta,
        Self::Csv,
        Self::Json,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Parquet => "Parquet",
            Self::Csv => "CSV",
            Self::Json => "JSON",
            Self::Iceberg => "Iceberg",
            Self::Delta => "Delta Lake",
        }
    }

    pub fn of_file(name: &str) -> Option<Self> {
        let name = name.to_ascii_lowercase();
        let name = name
            .strip_suffix(".gz")
            .or_else(|| name.strip_suffix(".zst"))
            .unwrap_or(&name);
        match name.rsplit_once('.')?.1 {
            "parquet" | "parq" => Some(Self::Parquet),
            "csv" | "tsv" => Some(Self::Csv),
            "json" | "jsonl" | "ndjson" => Some(Self::Json),
            _ => None,
        }
    }

    fn pattern(self) -> &'static str {
        match self {
            Self::Parquet => "**/*.parquet",
            Self::Csv => "**/*.csv",
            Self::Json => "**/*.json",
            Self::Iceberg | Self::Delta => "",
        }
    }
}

fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// The table function call that reads `location`. A folder of plain files is
/// read with everything below it. `metadata` is the Iceberg metadata file to
/// start from when the table has no version hint.
pub fn scan(location: &Location, format: Format, metadata: Option<&str>) -> String {
    let uri = location.uri();
    match format {
        Format::Delta => format!("delta_scan({})", literal(uri.trim_end_matches('/'))),
        Format::Iceberg => {
            let start = metadata.map_or_else(
                || uri.trim_end_matches('/').to_string(),
                |path| location.at(path).uri(),
            );
            format!("iceberg_scan({})", literal(&start))
        }
        plain => {
            let is_file = Format::of_file(&location.leaf()).is_some() || uri.contains('*');
            let target = if is_file {
                uri
            } else {
                format!("{}/{}", uri.trim_end_matches(['/', '\\']), plain.pattern())
            };
            match plain {
                Format::Csv => format!("read_csv({}, union_by_name = true)", literal(&target)),
                Format::Json => format!("read_json({}, union_by_name = true)", literal(&target)),
                _ => format!("read_parquet({}, union_by_name = true)", literal(&target)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_of_every_store() {
        let s3 = Location::parse(" s3://b/raw/orders/ ").unwrap();
        assert_eq!(s3.uri(), "s3://b/raw/orders/");
        assert_eq!(s3.leaf(), "orders");
        assert_eq!(s3.parent().unwrap().uri(), "s3://b/raw/");
        assert_eq!(s3.at("").parent(), None);
        assert_eq!(Location::parse("gs://b").unwrap().uri(), "gs://b/");
        for azure in [
            "abfss://lake@acct.dfs.core.windows.net/a/b",
            "az://acct.blob.core.windows.net/lake/a/b",
            "https://acct.blob.core.windows.net/lake/a/b",
        ] {
            assert_eq!(
                Location::parse(azure).unwrap().uri(),
                "abfss://lake@acct.dfs.core.windows.net/a/b"
            );
        }
    }

    #[test]
    fn a_signed_link_or_a_foreign_host_is_refused() {
        for text in [
            "s3://b/k?X-Amz-Signature=abc",
            "https://acct.blob.core.windows.net/c/k?sv=1&sig=abc",
            "https://evil.example/c/k",
            "abfss://c@acct.dfs.core.windows.net.evil.example/k",
            "s3://key:secret@b/k",
            "relative/file.parquet",
            "",
        ] {
            assert!(Location::parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn scans_quote_the_path_and_read_whole_folders() {
        let at = |uri: &str| Location::parse(uri).unwrap();
        assert_eq!(
            scan(&at("s3://b/it's/"), Format::Parquet, None),
            "read_parquet('s3://b/it''s/**/*.parquet', union_by_name = true)"
        );
        assert_eq!(
            scan(&at("s3://b/a.parquet"), Format::Parquet, None),
            "read_parquet('s3://b/a.parquet', union_by_name = true)"
        );
        assert_eq!(
            scan(&at("gs://b/t/"), Format::Delta, None),
            "delta_scan('gs://b/t')"
        );
        assert_eq!(
            scan(
                &at("s3://b/t/"),
                Format::Iceberg,
                Some("t/metadata/2.metadata.json")
            ),
            "iceberg_scan('s3://b/t/metadata/2.metadata.json')"
        );
    }
}
