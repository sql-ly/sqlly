//! Downloads and unpacks Microsoft's components after the user said yes.

use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::Duration;

use base64::Engine as _;
use serde::Deserialize;
use sha2::{Digest, Sha512};
use sqlly_core::DisplayMessage;
use tokio::io::AsyncWriteExt;

use super::{
    ComponentStatus, DacpacSettings, INSTALLED_MARKER, PackageNeed, RuntimeChoice, runtime_rid,
    status,
};
use crate::dacpac::error::{DacpacError, DacpacErrorKind};
use crate::dacpac::host::CancelFlag;

/// What is being fetched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallStep {
    Runtime { version: String },
    Package { label: String },
    Unpacking { label: String },
    Cleaning,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallProgress {
    pub step: InstallStep,
    /// 1-based.
    pub item: usize,
    pub items: usize,
    pub bytes: u64,
    pub total: Option<u64>,
}

/// Fetches whatever [`status`] says is missing. Refuses without consent: the
/// caller records it ([`DacpacSettings::accept`]) when the user clicks yes.
pub async fn install(
    settings: &DacpacSettings,
    cancel: &CancelFlag,
    progress: &mut (dyn FnMut(InstallProgress) + Send),
) -> Result<ComponentStatus, DacpacError> {
    if settings.consent.is_none() {
        return Err(super::not_installed());
    }
    let before = status(settings);
    let Some(manifest) = before.manifest.clone() else {
        return Err(super::launch(settings).expect_err("no helper"));
    };
    let folder = before.folder.clone();
    std::fs::create_dir_all(folder.join("downloads")).map_err(io_error)?;

    let client = client()?;
    let need_runtime = before.runtime.is_none();
    if need_runtime
        && matches!(
            settings.runtime,
            RuntimeChoice::System | RuntimeChoice::Custom
        )
    {
        return Err(DacpacError::new(
            DacpacErrorKind::ComponentsNotInstalled,
            DisplayMessage::new(
                "services.dacpac.runtime_not_found",
                format!(
                    "No .NET {major} runtime was found where Settings ▸ DACPAC points. Install .NET {major}, or choose \"Download for me\".",
                    major = manifest.runtime_major
                ),
            )
            .with_arg("major", manifest.runtime_major.to_string()),
        ));
    }
    let items = before.missing_packages.len() + usize::from(need_runtime);
    let mut item = 0;

    if need_runtime {
        item += 1;
        let runtime =
            find_runtime_download(&client, &settings.runtime_feed(), manifest.runtime_major)
                .await?;
        let version = runtime.version.clone();
        let step = InstallStep::Runtime {
            version: version.clone(),
        };
        let archive = folder.join("downloads").join(&runtime.name);
        download(
            &client,
            &runtime.url,
            &archive,
            Expected::Hex(&runtime.sha512),
            cancel,
            &mut |bytes, total| {
                progress(InstallProgress {
                    step: step.clone(),
                    item,
                    items,
                    bytes,
                    total,
                })
            },
        )
        .await?;
        progress(InstallProgress {
            step: InstallStep::Unpacking {
                label: format!(".NET {version}"),
            },
            item,
            items,
            bytes: 0,
            total: None,
        });
        let target = folder.join("dotnet").join(&version);
        let archive_for_task = archive.clone();
        blocking(move || unpack_runtime(&archive_for_task, &target)).await?;
        let _ = std::fs::remove_file(&archive);
    }

    let packages = folder.join("packages");
    let feed = settings.package_feed();
    for package in &before.missing_packages {
        if cancel.load(Ordering::Relaxed) {
            return Err(DacpacError::cancelled());
        }
        item += 1;
        let label = package.label();
        let id = package.id.to_lowercase();
        let version = package.version.to_lowercase();
        let url = format!("{feed}{id}/{version}/{id}.{version}.nupkg");
        let file = folder
            .join("downloads")
            .join(format!("{id}.{version}.nupkg"));
        let step = InstallStep::Package {
            label: label.clone(),
        };
        download(
            &client,
            &url,
            &file,
            Expected::Base64(&package.sha512),
            cancel,
            &mut |bytes, total| {
                progress(InstallProgress {
                    step: step.clone(),
                    item,
                    items,
                    bytes,
                    total,
                })
            },
        )
        .await?;
        let (package_for_task, packages_for_task, file_for_task) =
            (package.clone(), packages.clone(), file.clone());
        blocking(move || unpack_package(&file_for_task, &packages_for_task, &package_for_task))
            .await?;
        let _ = std::fs::remove_file(&file);
    }

    if settings.remove_old_versions {
        progress(InstallProgress {
            step: InstallStep::Cleaning,
            item: items,
            items,
            bytes: 0,
            total: None,
        });
        let keep: Vec<String> = manifest.packages.iter().map(|p| p.path.clone()).collect();
        let packages_for_task = packages.clone();
        let _ = blocking(move || {
            prune_packages(&packages_for_task, &keep);
            Ok(())
        })
        .await;
    }
    let _ = std::fs::remove_dir(folder.join("downloads"));

    let after = status(settings);
    if !after.ready() {
        return Err(DacpacError::component_failed(
            "the components were downloaded but the helper still cannot start",
        ));
    }
    Ok(after)
}

/// Deletes everything SQLLY downloaded. The components folder itself is only
/// removed if nothing else is left in it.
pub fn remove_downloads(settings: &DacpacSettings) -> std::io::Result<()> {
    let folder = settings.components_folder();
    for part in ["packages", "dotnet", "downloads"] {
        let path = folder.join(part);
        if path.exists() {
            std::fs::remove_dir_all(&path)?;
        }
    }
    let _ = std::fs::remove_dir(&folder);
    Ok(())
}

fn client() -> Result<reqwest::Client, DacpacError> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    reqwest::Client::builder()
        .user_agent(concat!("SQLLY/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(120))
        .build()
        .map_err(|error| download_failed("", error.to_string()))
}

enum Expected<'a> {
    Hex(&'a str),
    Base64(&'a str),
}

impl Expected<'_> {
    fn matches(&self, digest: &[u8]) -> bool {
        match self {
            Expected::Hex(hex) => {
                let actual: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
                actual.eq_ignore_ascii_case(hex)
            }
            Expected::Base64(text) => {
                base64::engine::general_purpose::STANDARD.encode(digest) == *text
            }
        }
    }
}

/// Streams `url` into `file`, hashing as it goes. A file whose hash differs is
/// deleted and reported; nothing from it is used.
async fn download(
    client: &reqwest::Client,
    url: &str,
    file: &Path,
    expected: Expected<'_>,
    cancel: &CancelFlag,
    progress: &mut (dyn FnMut(u64, Option<u64>) + Send),
) -> Result<(), DacpacError> {
    let mut response = client
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|error| download_failed(url, error.to_string()))?;
    let total = response.content_length();
    let partial = file.with_extension("part");
    let mut out = tokio::fs::File::create(&partial).await.map_err(io_error)?;
    let mut hasher = Sha512::new();
    let mut bytes = 0u64;
    progress(0, total);
    let result = async {
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| download_failed(url, error.to_string()))?
        {
            if cancel.load(Ordering::Relaxed) {
                return Err(DacpacError::cancelled());
            }
            hasher.update(&chunk);
            out.write_all(&chunk).await.map_err(io_error)?;
            bytes += chunk.len() as u64;
            progress(bytes, total);
        }
        out.flush().await.map_err(io_error)?;
        if !expected.matches(&hasher.finalize()) {
            return Err(DacpacError::new(
                DacpacErrorKind::DownloadFailed,
                DisplayMessage::new(
                    "services.dacpac.download_tampered",
                    format!("The download from {url} is not the file SQLLY expected, so it was thrown away."),
                )
                .with_arg("url", url),
            ));
        }
        Ok(())
    }
    .await;
    drop(out);
    match result {
        Ok(()) => tokio::fs::rename(&partial, file).await.map_err(io_error),
        Err(error) => {
            let _ = tokio::fs::remove_file(&partial).await;
            Err(error)
        }
    }
}

/// Unpacks only the files the helper loads, into a staging folder that is
/// moved into place whole, then marks it with the package hash.
fn unpack_package(nupkg: &Path, packages: &Path, package: &PackageNeed) -> Result<(), DacpacError> {
    let reader = std::fs::File::open(nupkg).map_err(io_error)?;
    let mut archive = zip::ZipArchive::new(reader).map_err(|error| bad_archive(nupkg, error))?;
    let staging = packages
        .join(".staging")
        .join(package.path.replace('/', "_"));
    let _ = std::fs::remove_dir_all(&staging);
    for file in &package.files {
        let name = if archive.index_for_name(file).is_some() {
            file.clone()
        } else {
            percent_encode(file)
        };
        let mut entry = archive
            .by_name(&name)
            .map_err(|error| bad_archive(nupkg, format!("{file}: {error}")))?;
        let target = staging.join(file);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(io_error)?;
        }
        let mut out = std::fs::File::create(&target).map_err(io_error)?;
        std::io::copy(&mut entry, &mut out).map_err(io_error)?;
    }
    std::fs::create_dir_all(&staging).map_err(io_error)?;
    std::fs::write(staging.join(INSTALLED_MARKER), &package.sha512).map_err(io_error)?;
    let target = packages.join(&package.path);
    if target.exists() {
        std::fs::remove_dir_all(&target).map_err(io_error)?;
    }
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(io_error)?;
    }
    std::fs::rename(&staging, &target).map_err(io_error)?;
    let _ = std::fs::remove_dir(packages.join(".staging"));
    Ok(())
}

/// NuGet stores `+` and spaces percent-encoded in the zip.
fn percent_encode(path: &str) -> String {
    path.replace('%', "%25")
        .replace('+', "%2B")
        .replace(' ', "%20")
}

fn unpack_runtime(archive: &Path, target: &Path) -> Result<(), DacpacError> {
    let staging = target.with_extension("staging");
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging).map_err(io_error)?;
    let file = std::fs::File::open(archive).map_err(io_error)?;
    if archive
        .extension()
        .is_some_and(|extension| extension == "zip")
    {
        let mut zip = zip::ZipArchive::new(file).map_err(|error| bad_archive(archive, error))?;
        // `extract` refuses entries that would land outside `staging`.
        zip.extract(&staging)
            .map_err(|error| bad_archive(archive, error))?;
    } else {
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(file));
        tar.set_preserve_permissions(true);
        for entry in tar.entries().map_err(io_error)? {
            let mut entry = entry.map_err(io_error)?;
            // `unpack_in` refuses `..` and absolute paths.
            entry.unpack_in(&staging).map_err(io_error)?;
        }
    }
    if target.exists() {
        std::fs::remove_dir_all(target).map_err(io_error)?;
    }
    std::fs::rename(&staging, target).map_err(io_error)
}

fn prune_packages(packages: &Path, keep: &[String]) {
    let Ok(ids) = std::fs::read_dir(packages) else {
        return;
    };
    for id in ids.flatten() {
        let Ok(versions) = std::fs::read_dir(id.path()) else {
            continue;
        };
        for version in versions.flatten() {
            let relative = format!(
                "{}/{}",
                id.file_name().to_string_lossy(),
                version.file_name().to_string_lossy()
            );
            if !keep.contains(&relative) {
                let _ = std::fs::remove_dir_all(version.path());
            }
        }
        let _ = std::fs::remove_dir(id.path());
    }
}

struct RuntimeDownload {
    version: String,
    name: String,
    url: String,
    sha512: String,
}

#[derive(Deserialize)]
struct ReleasesFile {
    #[serde(rename = "latest-runtime")]
    latest_runtime: String,
    releases: Vec<Release>,
}

#[derive(Deserialize)]
struct Release {
    runtime: Option<ReleaseRuntime>,
}

#[derive(Deserialize)]
struct ReleaseRuntime {
    version: String,
    files: Vec<ReleaseFile>,
}

#[derive(Deserialize)]
struct ReleaseFile {
    name: String,
    rid: Option<String>,
    url: String,
    hash: String,
}

/// The newest .NET runtime of `major` for this system, from Microsoft's
/// release metadata (which also carries each archive's SHA-512).
async fn find_runtime_download(
    client: &reqwest::Client,
    feed: &str,
    major: u32,
) -> Result<RuntimeDownload, DacpacError> {
    let url = format!("{feed}release-metadata/{major}.0/releases.json");
    let releases: ReleasesFile = client
        .get(&url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|error| download_failed(&url, error.to_string()))?
        .json()
        .await
        .map_err(|error| download_failed(&url, error.to_string()))?;
    pick_runtime(&releases, feed, &runtime_rid())
        .ok_or_else(|| download_failed(&url, format!("no .NET runtime for {}", runtime_rid())))
}

fn pick_runtime(releases: &ReleasesFile, feed: &str, rid: &str) -> Option<RuntimeDownload> {
    let extension = if rid.starts_with("win") {
        "zip"
    } else {
        "tar.gz"
    };
    let wanted = format!("dotnet-runtime-{rid}.{extension}");
    let runtime = releases
        .releases
        .iter()
        .filter_map(|release| release.runtime.as_ref())
        .find(|runtime| runtime.version == releases.latest_runtime)?;
    let file = runtime
        .files
        .iter()
        .find(|file| file.name == wanted && file.rid.as_deref() == Some(rid))?;
    // A mirror keeps Microsoft's layout; the hash still comes from the metadata.
    let url = match file.url.strip_prefix(super::DOTNET_FEED) {
        Some(rest) => format!("{feed}{rest}"),
        None => file.url.clone(),
    };
    Some(RuntimeDownload {
        version: runtime.version.clone(),
        name: format!("dotnet-runtime-{}-{rid}.{extension}", runtime.version),
        url,
        sha512: file.hash.clone(),
    })
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, DacpacError> + Send + 'static,
) -> Result<T, DacpacError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| DacpacError::component_failed(error.to_string()))?
}

fn io_error(error: std::io::Error) -> DacpacError {
    let detail = error.to_string();
    DacpacError::new(
        DacpacErrorKind::Io,
        DisplayMessage::new(
            "services.dacpac.io",
            format!("The file could not be read or written. {detail}"),
        )
        .with_arg("detail", detail),
    )
}

fn bad_archive(path: &Path, error: impl std::fmt::Display) -> DacpacError {
    download_failed(&path.display().to_string(), error.to_string())
}

fn download_failed(url: &str, detail: String) -> DacpacError {
    DacpacError::new(
        DacpacErrorKind::DownloadFailed,
        DisplayMessage::new(
            "services.dacpac.download_failed",
            format!("A component could not be downloaded ({url}): {detail}"),
        )
        .with_arg("url", url)
        .with_arg("detail", detail),
    )
}

#[cfg(test)]
pub(super) mod test_support {
    use super::*;

    pub fn unpack(nupkg: &Path, packages: &Path, package: &PackageNeed) -> Result<(), DacpacError> {
        unpack_package(nupkg, packages, package)
    }

    pub fn expected_base64_matches(text: &str, digest: &[u8]) -> bool {
        Expected::Base64(text).matches(digest)
    }

    pub fn expected_hex_matches(text: &str, digest: &[u8]) -> bool {
        Expected::Hex(text).matches(digest)
    }

    pub fn pick(json: &str, feed: &str, rid: &str) -> Option<(String, String, String)> {
        let releases: ReleasesFile = serde_json::from_str(json).ok()?;
        pick_runtime(&releases, feed, rid).map(|r| (r.version, r.name, r.url))
    }

    pub fn prune(packages: &Path, keep: &[String]) {
        prune_packages(packages, keep)
    }
}
