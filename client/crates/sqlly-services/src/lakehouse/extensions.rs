//! DuckDB extensions: what a source needs, and getting them with consent.
//!
//! DuckDB reads object storage, Delta and Iceberg through extensions, which
//! are compiled code. SQLLY fetches one only after the user agreed, over
//! HTTPS from DuckDB's own host, for the exact engine version and platform.
//! DuckDB checks its signature on every load but has no way to pin a file, so
//! the SHA-256 of what was first fetched is kept here and compared before
//! every load.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlly_ai::outbound::{Client, Feature, error_text};
use sqlly_core::DisplayMessage;
use sqlly_engines::duckdb::local_store::lake::EngineBuild;
use tokio_util::sync::CancellationToken;

use super::location::{Format, Location, Store};
use super::{LakeError, write_whole};

pub const HOST: &str = "extensions.duckdb.org";
const PINS_FILE: &str = "pins.json";
/// No extension is near this; it stops an endless or hostile answer.
const MAX_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Extension {
    Httpfs,
    Azure,
    Delta,
    Avro,
    Iceberg,
}

impl Extension {
    pub fn name(self) -> &'static str {
        match self {
            Self::Httpfs => "httpfs",
            Self::Azure => "azure",
            Self::Delta => "delta",
            Self::Avro => "avro",
            Self::Iceberg => "iceberg",
        }
    }
}

/// What reading `format` at `location` takes, in load order.
pub fn needed(location: &Location, format: Format) -> Vec<Extension> {
    let mut needed = match location.store() {
        Store::Local => Vec::new(),
        Store::S3 | Store::Gcs => vec![Extension::Httpfs],
        Store::Azure => vec![Extension::Azure],
    };
    match format {
        Format::Delta => needed.push(Extension::Delta),
        Format::Iceberg => needed.extend([Extension::Avro, Extension::Iceberg]),
        Format::Parquet | Format::Csv | Format::Json => {}
    }
    needed
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Pin {
    sha256: String,
}

/// The extension files of one engine build.
#[derive(Debug, Clone)]
pub struct ExtensionStore {
    folder: PathBuf,
    build: EngineBuild,
}

fn changed(extension: Extension) -> LakeError {
    LakeError::Message(
        DisplayMessage::new(
            "workbench.lakehouse.extension_changed",
            format!(
                "The {} extension on this computer is not the file SQLLY downloaded, so it was not loaded. Remove the extensions and download them again.",
                extension.name()
            ),
        )
        .with_arg("name", extension.name()),
    )
}

fn hash(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `v2.0.1` and `osx_arm64` become parts of a path and a URL.
fn is_part(text: &str) -> bool {
    !text.is_empty()
        && !text.contains("..")
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

impl ExtensionStore {
    pub fn new(root: &Path, build: EngineBuild) -> Result<Self, LakeError> {
        if !is_part(&build.version) || !is_part(&build.platform) {
            return Err(LakeError::other(format!(
                "DuckDB reported an unusual build: {} {}",
                build.version, build.platform
            )));
        }
        Ok(Self {
            folder: root
                .join("extensions")
                .join(&build.version)
                .join(&build.platform),
            build,
        })
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }

    pub fn build(&self) -> &EngineBuild {
        &self.build
    }

    fn file(&self, extension: Extension) -> PathBuf {
        self.folder
            .join(format!("{}.duckdb_extension", extension.name()))
    }

    pub fn url(&self, extension: Extension) -> String {
        format!(
            "https://{HOST}/{}/{}/{}.duckdb_extension.gz",
            self.build.version,
            self.build.platform,
            extension.name()
        )
    }

    fn pins(&self) -> Result<BTreeMap<String, Pin>, LakeError> {
        match std::fs::read(self.folder.join(PINS_FILE)) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(LakeError::other),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(error) => Err(LakeError::other(error)),
        }
    }

    pub fn missing(&self, needed: &[Extension]) -> Vec<Extension> {
        needed
            .iter()
            .copied()
            .filter(|extension| !self.file(*extension).is_file())
            .collect()
    }

    /// The file to load, after comparing it with what was first stored.
    pub fn verified(&self, extension: Extension) -> Result<PathBuf, LakeError> {
        let path = self.file(extension);
        let bytes = std::fs::read(&path).map_err(LakeError::other)?;
        match self.pins()?.get(extension.name()) {
            Some(pin) if pin.sha256 == hash(&bytes) => Ok(path),
            _ => Err(changed(extension)),
        }
    }

    /// Store `bytes`, plain or gzip, as `extension` and pin them.
    pub fn store(&self, extension: Extension, bytes: &[u8]) -> Result<(), LakeError> {
        let mut plain = Vec::new();
        let bytes = if bytes.starts_with(&[0x1f, 0x8b]) {
            flate2::read::GzDecoder::new(bytes)
                .take(MAX_BYTES + 1)
                .read_to_end(&mut plain)
                .map_err(LakeError::other)?;
            plain.as_slice()
        } else {
            bytes
        };
        if bytes.is_empty() || bytes.len() as u64 > MAX_BYTES {
            return Err(LakeError::other(format!(
                "{}: {} bytes",
                extension.name(),
                bytes.len()
            )));
        }
        let mut pins = self.pins()?;
        pins.insert(
            extension.name().to_string(),
            Pin {
                sha256: hash(bytes),
            },
        );
        write_whole(&self.file(extension), bytes)?;
        write_whole(
            &self.folder.join(PINS_FILE),
            &serde_json::to_vec_pretty(&pins).map_err(LakeError::other)?,
        )
    }

    /// Store a file the user downloaded elsewhere, for a machine without
    /// internet access. Its name says which extension it is.
    pub fn store_file(&self, path: &Path) -> Result<Extension, LakeError> {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let extension = [
            Extension::Httpfs,
            Extension::Azure,
            Extension::Delta,
            Extension::Avro,
            Extension::Iceberg,
        ]
        .into_iter()
        .find(|extension| {
            name.strip_prefix(extension.name())
                .is_some_and(|rest| rest.starts_with(".duckdb_extension"))
        })
        .ok_or_else(|| {
            LakeError::Message(DisplayMessage::new(
                "workbench.lakehouse.extension_file_name",
                "Choose a DuckDB extension file, such as httpfs.duckdb_extension.gz.",
            ))
        })?;
        let size = std::fs::metadata(path).map_err(LakeError::other)?.len();
        if size > MAX_BYTES {
            return Err(LakeError::other(format!("{name}: {size} bytes")));
        }
        self.store(extension, &std::fs::read(path).map_err(LakeError::other)?)?;
        Ok(extension)
    }

    /// Fetch `extensions`. Call this only after the user agreed.
    pub async fn download(
        &self,
        extensions: &[Extension],
        cancel: &CancellationToken,
    ) -> Result<(), LakeError> {
        let client = super::browse::client(Feature::DuckDbExtensions)?;
        for extension in extensions {
            let url = self.url(*extension);
            let bytes = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(LakeError::Cancelled),
                bytes = fetch(&client, &url, *extension, &self.build) => bytes?,
            };
            let store = self.clone();
            let extension = *extension;
            tokio::task::spawn_blocking(move || store.store(extension, &bytes))
                .await
                .map_err(LakeError::other)??;
        }
        Ok(())
    }

    /// Delete the files of this build and their pins.
    pub fn remove_all(&self) -> Result<(), LakeError> {
        match std::fs::remove_dir_all(&self.folder) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                Err(LakeError::other(error))
            }
            _ => Ok(()),
        }
    }
}

async fn fetch(
    client: &Client,
    url: &str,
    extension: Extension,
    build: &EngineBuild,
) -> Result<Vec<u8>, LakeError> {
    let failed = |error: reqwest::Error| {
        let error = error_text(&error);
        LakeError::Message(
            DisplayMessage::new(
                "workbench.lakehouse.download_failed",
                format!("Could not download from {HOST}: {error}"),
            )
            .with_arg("host", HOST)
            .with_arg("error", error),
        )
    };
    let mut response = client
        .get(url)
        .timeout(Duration::from_secs(600))
        .send()
        .await
        .map_err(failed)?;
    if matches!(response.status().as_u16(), 403 | 404) {
        return Err(LakeError::Message(
            DisplayMessage::new(
                "workbench.lakehouse.extension_not_published",
                format!(
                    "DuckDB does not publish the {} extension for {} {}.",
                    extension.name(),
                    build.platform,
                    build.version
                ),
            )
            .with_arg("name", extension.name())
            .with_arg("platform", &build.platform)
            .with_arg("version", &build.version),
        ));
    }
    response = response.error_for_status().map_err(failed)?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(failed)? {
        if (bytes.len() + chunk.len()) as u64 > MAX_BYTES {
            return Err(LakeError::other(format!("{url}: over {MAX_BYTES} bytes")));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(root: &Path) -> ExtensionStore {
        ExtensionStore::new(
            root,
            EngineBuild {
                version: "v2.0.1".into(),
                platform: "osx_arm64".into(),
            },
        )
        .unwrap()
    }

    #[tokio::test]
    async fn offline_no_extension_is_fetched() {
        let _offline = sqlly_ai::outbound::OfflineHere::start();
        let root = tempfile::tempdir().unwrap();
        let store = store(root.path());
        let error = store
            .download(&[Extension::Httpfs], &CancellationToken::new())
            .await
            .unwrap_err();
        let said = error.message().fallback().to_string();
        assert!(
            said.contains(&sqlly_ai::outbound::NotSent::Offline.to_string()),
            "{said}"
        );
        assert_eq!(store.missing(&[Extension::Httpfs]), [Extension::Httpfs]);
    }

    #[test]
    fn a_local_parquet_file_needs_nothing() {
        let at = |uri: &str| Location::parse(uri).unwrap();
        let local = Location::Local {
            path: PathBuf::from("/data/a.parquet"),
        };
        assert!(needed(&local, Format::Parquet).is_empty());
        assert_eq!(needed(&local, Format::Delta), [Extension::Delta]);
        assert_eq!(
            needed(&at("s3://b/t"), Format::Iceberg),
            [Extension::Httpfs, Extension::Avro, Extension::Iceberg]
        );
    }

    #[test]
    fn a_file_that_changed_after_it_was_stored_is_not_loaded() {
        use std::io::Write;
        let root = tempfile::tempdir().unwrap();
        let store = store(root.path());
        assert_eq!(store.missing(&[Extension::Httpfs]), vec![Extension::Httpfs]);
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(b"machine code").unwrap();
        store
            .store(Extension::Httpfs, &gz.finish().unwrap())
            .unwrap();
        assert!(store.missing(&[Extension::Httpfs]).is_empty());
        let path = store.verified(Extension::Httpfs).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"machine code");
        std::fs::write(&path, b"other code").unwrap();
        assert!(store.verified(Extension::Httpfs).is_err());
        // A file nobody stored through here has no pin.
        std::fs::write(store.file(Extension::Delta), b"x").unwrap();
        assert!(store.verified(Extension::Delta).is_err());
    }

    #[test]
    fn an_offline_file_is_known_by_its_name() {
        let root = tempfile::tempdir().unwrap();
        let store = store(root.path());
        let good = root.path().join("azure.duckdb_extension");
        std::fs::write(&good, b"code").unwrap();
        assert_eq!(store.store_file(&good).unwrap(), Extension::Azure);
        let bad = root.path().join("shellfs.duckdb_extension");
        std::fs::write(&bad, b"code").unwrap();
        assert!(store.store_file(&bad).is_err());
    }

    #[test]
    fn a_build_name_cannot_leave_the_folder() {
        let build = EngineBuild {
            version: "../..".into(),
            platform: "x".into(),
        };
        assert!(ExtensionStore::new(Path::new("/r"), build).is_err());
    }
}
