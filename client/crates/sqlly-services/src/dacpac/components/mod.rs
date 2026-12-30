//! Microsoft's half of the DACPAC helper, fetched on the user's machine.
//!
//! SQLLY ships only its own helper: `sqlly-dacfx.dll` with its `deps.json`
//! and `runtimeconfig.json`. DacFx, the packages it pulls in and the .NET
//! runtime are Microsoft's, and two of those packages may not be
//! redistributed (ADR 026). So after the user agrees, the app downloads them
//! from NuGet and Microsoft into a components folder on this machine and
//! starts the helper with `dotnet exec --additionalprobingpath <packages>`.
//!
//! What to download is read from the helper's own `deps.json`: every package,
//! its exact version, the SHA-512 of its `.nupkg` and the files the .NET host
//! loads from it. Only those files are unpacked, so a mirror or a tampered
//! download cannot add anything the helper was not built against.

mod install;
mod settings;

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde::Deserialize;

pub use install::{InstallProgress, InstallStep, install, remove_downloads};
pub use settings::{
    Consent, DOTNET_FEED, DacpacSettings, MAX_PUBLISH_GRACE, MIN_PUBLISH_GRACE, NUGET_FEED,
    RuntimeChoice, components_folder_in, default_components_folder, settings_path,
};

use super::error::{DacpacError, DacpacErrorKind};

/// Our helper, framework-dependent: started by `dotnet exec`.
pub const HELPER_DLL: &str = "sqlly-dacfx.dll";
/// A self-contained development build of the helper (`SQLLY_DACFX_HOST`).
pub const HELPER_PROGRAM: &str = if cfg!(windows) {
    "sqlly-dacfx.exe"
} else {
    "sqlly-dacfx"
};
const DOTNET_PROGRAM: &str = if cfg!(windows) {
    "dotnet.exe"
} else {
    "dotnet"
};
/// Written last into an unpacked package; holds the `.nupkg` hash it came from.
const INSTALLED_MARKER: &str = ".sqlly-installed";
const FRAMEWORK: &str = "Microsoft.NETCore.App";

/// One NuGet package the helper loads files from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageNeed {
    pub id: String,
    pub version: String,
    /// `<id lower>/<version lower>`, the folder under the probing path.
    pub path: String,
    /// Base64 SHA-512 of the exact signed `.nupkg` the helper was built
    /// from (`sqlly-dacfx.packages.json`). Not deps.json's content hash,
    /// which leaves nuget.org's signature out.
    pub sha512: String,
    /// Paths inside the package the host loads on this system.
    pub files: Vec<String>,
}

impl PackageNeed {
    pub fn label(&self) -> String {
        format!("{} {}", self.id, self.version)
    }
}

/// What the shipped helper was built against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperManifest {
    pub helper: PathBuf,
    pub packages: Vec<PackageNeed>,
    /// The .NET major version the helper targets (`10`).
    pub runtime_major: u32,
}

impl HelperManifest {
    pub fn dacfx_version(&self) -> Option<&str> {
        self.packages
            .iter()
            .find(|package| package.id.eq_ignore_ascii_case("Microsoft.SqlServer.DacFx"))
            .map(|package| package.version.as_str())
    }

    /// Reads `<helper>.deps.json` and `<helper>.runtimeconfig.json`.
    pub fn read(helper: &Path) -> Result<Self, DacpacError> {
        let stem = helper.with_extension("");
        let deps = read_json::<DepsFile>(&stem.with_extension("deps.json"))?;
        let hashes = read_json::<PackageHashes>(&stem.with_extension("packages.json"))?;
        let config = read_json::<RuntimeConfigFile>(&stem.with_extension("runtimeconfig.json"))?;
        let runtime_major = config
            .runtime_options
            .frameworks()
            .into_iter()
            .find(|framework| framework.name == FRAMEWORK)
            .and_then(|framework| major(&framework.version))
            .ok_or_else(|| broken_helper("runtimeconfig.json names no .NET version"))?;
        Ok(Self {
            helper: helper.to_path_buf(),
            packages: deps.packages(&platform_rids(), &hashes)?,
            runtime_major,
        })
    }
}

/// Where a usable `dotnet` is and why it was picked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeFound {
    pub dotnet: PathBuf,
    /// The newest `Microsoft.NETCore.App` of the right major version.
    pub version: String,
    pub source: RuntimeSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeSource {
    System,
    Downloaded,
    Custom,
}

/// Everything the DACPAC section of Settings and the first-run prompt show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentStatus {
    pub folder: PathBuf,
    /// `None`: this copy of SQLLY has no helper at all (Mac App Store edition,
    /// or a local build without `BUNDLE_DACFX`).
    pub manifest: Option<HelperManifest>,
    pub runtime: Option<RuntimeFound>,
    /// Packages not yet unpacked into the components folder.
    pub missing_packages: Vec<PackageNeed>,
    pub consented: bool,
    /// The helper is a self-contained program that needs nothing downloaded.
    pub self_contained: Option<PathBuf>,
}

impl ComponentStatus {
    pub fn ready(&self) -> bool {
        self.self_contained.is_some()
            || (self.manifest.is_some()
                && self.runtime.is_some()
                && self.missing_packages.is_empty())
    }

    /// The helper exists and something can be downloaded to make it ready.
    pub fn installable(&self) -> bool {
        self.self_contained.is_none() && self.manifest.is_some() && !self.ready()
    }

    pub fn packages_folder(&self) -> PathBuf {
        self.folder.join("packages")
    }
}

/// How to start the helper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
}

/// Looks at the disk only (no process is started), so the app can call it on
/// its UI thread when the DACPAC window opens.
pub fn status(settings: &DacpacSettings) -> ComponentStatus {
    // Files we may need, beside the helper: deps.json, runtimeconfig.json
    // and packages.json (see `HelperManifest::read`).
    let folder = settings.components_folder();
    let consented = settings.consent.is_some();
    let helper = locate_helper(settings);
    let empty = |self_contained| ComponentStatus {
        folder: folder.clone(),
        manifest: None,
        runtime: None,
        missing_packages: Vec::new(),
        consented,
        self_contained,
    };
    let Some(helper) = helper else {
        return empty(None);
    };
    if !is_dll(&helper) {
        return empty(Some(helper));
    }
    let Ok(manifest) = HelperManifest::read(&helper) else {
        return empty(None);
    };
    let packages = folder.join("packages");
    let missing_packages = manifest
        .packages
        .iter()
        .filter(|package| !package_installed(&packages, package))
        .cloned()
        .collect();
    let runtime = find_runtime(settings, &folder, manifest.runtime_major);
    ComponentStatus {
        folder,
        manifest: Some(manifest),
        runtime,
        missing_packages,
        consented,
        self_contained: None,
    }
}

/// How to start a ready helper, or why it cannot start yet.
pub fn launch(settings: &DacpacSettings) -> Result<Launch, DacpacError> {
    let status = status(settings);
    if let Some(program) = status.self_contained {
        return Ok(Launch {
            program,
            args: Vec::new(),
            env: Vec::new(),
        });
    }
    let Some(manifest) = &status.manifest else {
        return Err(DacpacError::new(
            DacpacErrorKind::ComponentMissing,
            sqlly_core::DisplayMessage::new(
                "services.dacpac.component_missing",
                "This copy of SQLLY does not include the DACPAC component.",
            ),
        ));
    };
    let Some(runtime) = &status.runtime else {
        return Err(not_installed());
    };
    if !status.missing_packages.is_empty() {
        return Err(not_installed());
    }
    Ok(dotnet_launch(
        runtime,
        &status.packages_folder(),
        &manifest.helper,
    ))
}

fn dotnet_launch(runtime: &RuntimeFound, packages: &Path, helper: &Path) -> Launch {
    let mut env = vec![
        // Never look beside a global install for another runtime, and no
        // first-run banner or telemetry from the host.
        ("DOTNET_MULTILEVEL_LOOKUP".into(), "0".into()),
        ("DOTNET_NOLOGO".into(), "1".into()),
        ("DOTNET_CLI_TELEMETRY_OPTOUT".into(), "1".into()),
    ];
    if let Some(root) = runtime.dotnet.parent() {
        env.push(("DOTNET_ROOT".into(), root.as_os_str().to_owned()));
    }
    Launch {
        program: runtime.dotnet.clone(),
        args: vec![
            "exec".into(),
            "--additionalprobingpath".into(),
            packages.as_os_str().to_owned(),
            helper.as_os_str().to_owned(),
        ],
        env,
    }
}

pub(crate) fn not_installed() -> DacpacError {
    DacpacError::new(
        DacpacErrorKind::ComponentsNotInstalled,
        sqlly_core::DisplayMessage::new(
            "services.dacpac.components_not_installed",
            "DACPAC needs Microsoft's DacFx and the .NET runtime, which SQLLY is not allowed to ship. Install them from the DACPAC window or Settings ▸ DACPAC.",
        ),
    )
}

/// The helper to use: `SQLLY_DACFX_HOST`, then Settings, then the one that
/// ships with SQLLY.
pub fn locate_helper(settings: &DacpacSettings) -> Option<PathBuf> {
    if let Some(path) = std::env::var_os(super::host::OVERRIDE_VARIABLE).map(PathBuf::from) {
        return path.is_file().then_some(path);
    }
    if let Some(path) = settings.helper_path() {
        return path.is_file().then_some(path);
    }
    super::host::locate_host()
}

fn is_dll(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("dll"))
}

fn package_installed(packages: &Path, package: &PackageNeed) -> bool {
    let folder = packages.join(&package.path);
    std::fs::read_to_string(folder.join(INSTALLED_MARKER))
        .is_ok_and(|hash| hash.trim() == package.sha512)
        && package.files.iter().all(|file| folder.join(file).is_file())
}

/// Picks a runtime as the setting says. Reads folder names only.
pub fn find_runtime(
    settings: &DacpacSettings,
    components: &Path,
    major: u32,
) -> Option<RuntimeFound> {
    let downloaded = || {
        newest_downloaded(components, major).map(|(dotnet, version)| RuntimeFound {
            dotnet,
            version,
            source: RuntimeSource::Downloaded,
        })
    };
    let system = || {
        system_dotnet_candidates().into_iter().find_map(|dotnet| {
            newest_framework(&dotnet, major).map(|version| RuntimeFound {
                dotnet,
                version,
                source: RuntimeSource::System,
            })
        })
    };
    match settings.runtime {
        RuntimeChoice::Auto => system().or_else(downloaded),
        RuntimeChoice::System => system(),
        RuntimeChoice::Downloaded => downloaded(),
        RuntimeChoice::Custom => {
            let dotnet = settings.dotnet_path()?;
            let version = newest_framework(&dotnet, major)?;
            Some(RuntimeFound {
                dotnet,
                version,
                source: RuntimeSource::Custom,
            })
        }
    }
}

/// `<components>/dotnet/<version>/dotnet` with a matching shared framework.
fn newest_downloaded(components: &Path, major: u32) -> Option<(PathBuf, String)> {
    let mut found: Vec<(Vec<u32>, PathBuf, String)> = std::fs::read_dir(components.join("dotnet"))
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let dotnet = entry.path().join(DOTNET_PROGRAM);
            let version = newest_framework(&dotnet, major)?;
            Some((version_key(&version), dotnet, version))
        })
        .collect();
    found.sort();
    found.pop().map(|(_, dotnet, version)| (dotnet, version))
}

/// The newest `shared/Microsoft.NETCore.App/<major>.*` beside a `dotnet`.
pub fn newest_framework(dotnet: &Path, major: u32) -> Option<String> {
    if !dotnet.is_file() {
        return None;
    }
    // /usr/local/bin/dotnet is often a link into the real install.
    let real = dotnet.canonicalize().ok()?;
    let shared = real.parent()?.join("shared").join(FRAMEWORK);
    std::fs::read_dir(shared)
        .ok()?
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|version| major_of(version) == Some(major) && !version.contains('-'))
        .max_by_key(|version| version_key(version))
}

fn system_dotnet_candidates() -> Vec<PathBuf> {
    let mut found = Vec::new();
    if let Some(root) = std::env::var_os("DOTNET_ROOT").filter(|v| !v.is_empty()) {
        found.push(PathBuf::from(root).join(DOTNET_PROGRAM));
    }
    if let Some(path) = std::env::var_os("PATH") {
        found.extend(std::env::split_paths(&path).map(|dir| dir.join(DOTNET_PROGRAM)));
    }
    if cfg!(windows) {
        for variable in ["ProgramFiles", "ProgramW6432"] {
            if let Some(dir) = std::env::var_os(variable) {
                found.push(PathBuf::from(dir).join("dotnet").join(DOTNET_PROGRAM));
            }
        }
    } else {
        // An app started from Finder or a desktop menu has a short PATH.
        for dir in [
            "/usr/local/share/dotnet",
            "/opt/homebrew/opt/dotnet/libexec",
            "/usr/local/opt/dotnet/libexec",
            "/usr/share/dotnet",
            "/usr/lib/dotnet",
            "/usr/lib64/dotnet",
            "/opt/dotnet",
        ] {
            found.push(Path::new(dir).join(DOTNET_PROGRAM));
        }
    }
    if let Some(home) = dirs::home_dir() {
        found.push(home.join(".dotnet").join(DOTNET_PROGRAM));
    }
    found
}

fn major(version: &str) -> Option<u32> {
    major_of(version)
}

fn major_of(version: &str) -> Option<u32> {
    version.split('.').next()?.parse().ok()
}

fn version_key(version: &str) -> Vec<u32> {
    version
        .split(['.', '-'])
        .map(|part| part.parse().unwrap_or(0))
        .collect()
}

/// The runtime identifiers whose native files this system loads, most
/// specific first, as the .NET host's own graph would pick them.
pub(crate) fn platform_rids() -> Vec<String> {
    let os = if cfg!(target_os = "macos") {
        "osx"
    } else if cfg!(windows) {
        "win"
    } else {
        "linux"
    };
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x64"
    };
    let mut rids = vec![format!("{os}-{arch}"), os.to_string()];
    if !cfg!(windows) {
        rids.push(format!("unix-{arch}"));
        rids.push("unix".to_string());
    }
    rids.push("any".to_string());
    rids
}

/// The runtime identifier of the .NET runtime archive for this system.
pub(crate) fn runtime_rid() -> String {
    platform_rids().remove(0)
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, DacpacError> {
    let data = std::fs::read(path)
        .map_err(|error| broken_helper(format!("{}: {error}", path.display())))?;
    serde_json::from_slice(&data)
        .map_err(|error| broken_helper(format!("{}: {error}", path.display())))
}

fn broken_helper(detail: impl Into<String>) -> DacpacError {
    DacpacError::component_failed(detail)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DepsFile {
    runtime_target: RuntimeTarget,
    targets: std::collections::BTreeMap<String, std::collections::BTreeMap<String, TargetEntry>>,
    libraries: std::collections::BTreeMap<String, Library>,
}

#[derive(Deserialize)]
struct RuntimeTarget {
    name: String,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct TargetEntry {
    runtime: std::collections::BTreeMap<String, serde_json::Value>,
    native: std::collections::BTreeMap<String, serde_json::Value>,
    resources: std::collections::BTreeMap<String, serde_json::Value>,
    runtime_targets: std::collections::BTreeMap<String, RuntimeTargetAsset>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RuntimeTargetAsset {
    rid: Option<String>,
}

#[derive(Deserialize)]
struct Library {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    path: Option<String>,
}

/// `sqlly-dacfx.packages.json`, written by the helper's build.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PackageHashes {
    nupkg_sha512: std::collections::BTreeMap<String, String>,
}

impl DepsFile {
    fn packages(
        &self,
        rids: &[String],
        hashes: &PackageHashes,
    ) -> Result<Vec<PackageNeed>, DacpacError> {
        let target = self
            .targets
            .get(&self.runtime_target.name)
            .ok_or_else(|| broken_helper("deps.json has no runtime target"))?;
        let mut packages = Vec::new();
        for (key, library) in &self.libraries {
            if library.kind != "package" {
                continue;
            }
            let (id, version) = key
                .split_once('/')
                .ok_or_else(|| broken_helper(format!("deps.json: odd library {key}")))?;
            let sha512 = hashes
                .nupkg_sha512
                .get(key)
                .filter(|hash| !hash.is_empty())
                .ok_or_else(|| broken_helper(format!("packages.json: {key} has no SHA-512")))?
                .clone();
            let path = library
                .path
                .clone()
                .unwrap_or_else(|| format!("{}/{}", id.to_lowercase(), version.to_lowercase()));
            // A package path must stay inside the probing folder.
            if !safe_relative(&path) {
                return Err(broken_helper(format!("deps.json: unsafe path {path}")));
            }
            let entry = target.get(key);
            let mut files: Vec<String> = entry
                .map(|entry| {
                    entry
                        .runtime
                        .keys()
                        .chain(entry.native.keys())
                        .chain(entry.resources.keys())
                        .cloned()
                        .chain(entry.runtime_targets.iter().filter_map(|(file, asset)| {
                            let rid = asset.rid.as_deref().unwrap_or("any");
                            rids.iter().any(|known| known == rid).then(|| file.clone())
                        }))
                        .collect()
                })
                .unwrap_or_default();
            // `_._` marks "nothing for this framework"; the host skips it.
            files.retain(|file| !file.ends_with("/_._"));
            if let Some(bad) = files.iter().find(|file| !safe_relative(file)) {
                return Err(broken_helper(format!("deps.json: unsafe path {bad}")));
            }
            files.sort();
            files.dedup();
            // Nothing of it is loaded on this system: no need to fetch it.
            if files.is_empty() {
                continue;
            }
            packages.push(PackageNeed {
                id: id.to_string(),
                version: version.to_string(),
                path,
                sha512,
                files,
            });
        }
        Ok(packages)
    }
}

/// Forward-slash relative path with no `..`, root or drive.
pub(crate) fn safe_relative(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains('\\')
        && !path.contains(':')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RuntimeConfigFile {
    runtime_options: RuntimeOptions,
}

#[derive(Deserialize)]
struct RuntimeOptions {
    framework: Option<Framework>,
    #[serde(default)]
    frameworks: Vec<Framework>,
}

impl RuntimeOptions {
    fn frameworks(&self) -> Vec<&Framework> {
        self.framework
            .iter()
            .chain(self.frameworks.iter())
            .collect()
    }
}

#[derive(Deserialize)]
struct Framework {
    name: String,
    version: String,
}

#[cfg(test)]
mod tests;
