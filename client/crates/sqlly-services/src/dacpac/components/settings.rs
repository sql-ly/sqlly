//! The DACPAC section of Settings, shared by the app and `sqlly-cli`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// NuGet's flat container, where DacFx and its packages are fetched from.
pub const NUGET_FEED: &str = "https://api.nuget.org/v3-flatcontainer/";
/// Microsoft's .NET download site (release metadata and runtime archives).
pub const DOTNET_FEED: &str = "https://builds.dotnet.microsoft.com/dotnet/";

/// Names another settings file; tests use it so they never touch the real one.
const SETTINGS_VARIABLE: &str = "SQLLY_DACPAC_SETTINGS";

/// Which .NET runtime starts the helper.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeChoice {
    /// A .NET installed on this computer if it is new enough, else the one
    /// SQLLY downloaded.
    #[default]
    Auto,
    /// Only a .NET installed on this computer.
    System,
    /// Only the .NET SQLLY downloaded into the components folder.
    Downloaded,
    /// The `dotnet` program at [`DacpacSettings::dotnet_path`].
    Custom,
}

impl RuntimeChoice {
    pub const ALL: [RuntimeChoice; 4] = [
        RuntimeChoice::Auto,
        RuntimeChoice::System,
        RuntimeChoice::Downloaded,
        RuntimeChoice::Custom,
    ];

    pub fn key(self) -> &'static str {
        match self {
            RuntimeChoice::Auto => "auto",
            RuntimeChoice::System => "system",
            RuntimeChoice::Downloaded => "downloaded",
            RuntimeChoice::Custom => "custom",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|choice| choice.key() == key)
    }
}

/// The user agreed to download Microsoft's components and accepted their terms.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Consent {
    /// RFC 3339, UTC.
    pub accepted_at: String,
    /// The SQLLY version that asked.
    pub app_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DacpacSettings {
    /// Where downloaded components go. Empty: [`default_components_folder`].
    pub components_folder: Option<PathBuf>,
    pub runtime: RuntimeChoice,
    /// The `dotnet` program for [`RuntimeChoice::Custom`].
    pub dotnet_path: Option<PathBuf>,
    /// Another build of `sqlly-dacfx.dll` (or a self-contained `sqlly-dacfx`
    /// program) instead of the one that ships with SQLLY.
    pub helper_path: Option<PathBuf>,
    /// NuGet flat-container URL; a company mirror can stand in for nuget.org.
    /// Every package is still checked against the hash SQLLY was built with.
    pub package_feed: String,
    /// .NET download site; a mirror must keep Microsoft's layout.
    pub runtime_feed: String,
    /// Set when the user clicked "Yes, install them".
    pub consent: Option<Consent>,
    /// Delete package versions the current helper no longer uses after an install.
    pub remove_old_versions: bool,
    /// Where "Save as" starts for new DACPAC and BACPAC files. Empty: the
    /// app's export folder.
    pub export_folder: Option<PathBuf>,
    /// Where `.publish.xml` profiles are kept. Empty: `<config>/SQLLY/publish-profiles`.
    pub publish_profiles_folder: Option<PathBuf>,
    /// How long a cancelled publish or import may take to stop cleanly before
    /// the helper is killed.
    pub publish_cancel_grace_seconds: u32,
}

pub const MIN_PUBLISH_GRACE: u32 = 30;
pub const MAX_PUBLISH_GRACE: u32 = 600;

impl Default for DacpacSettings {
    fn default() -> Self {
        Self {
            components_folder: None,
            runtime: RuntimeChoice::Auto,
            dotnet_path: None,
            helper_path: None,
            package_feed: NUGET_FEED.to_string(),
            runtime_feed: DOTNET_FEED.to_string(),
            consent: None,
            remove_old_versions: true,
            export_folder: None,
            publish_profiles_folder: None,
            publish_cancel_grace_seconds: 120,
        }
    }
}

impl DacpacSettings {
    pub fn load() -> Self {
        Self::load_from(&settings_path())
    }

    pub fn load_from(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|data| serde_json::from_slice(&data).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> std::io::Result<()> {
        self.save_to(&settings_path())
    }

    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        if let Some(folder) = path.parent() {
            std::fs::create_dir_all(folder)?;
        }
        let data = serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?;
        let staging = path.with_extension("json.tmp");
        std::fs::write(&staging, data)?;
        std::fs::rename(&staging, path)
    }

    pub fn components_folder(&self) -> PathBuf {
        non_empty(&self.components_folder).unwrap_or_else(default_components_folder)
    }

    pub fn package_feed(&self) -> String {
        with_slash(&self.package_feed, NUGET_FEED)
    }

    pub fn runtime_feed(&self) -> String {
        with_slash(&self.runtime_feed, DOTNET_FEED)
    }

    pub fn export_folder(&self) -> Option<PathBuf> {
        non_empty(&self.export_folder)
    }

    pub fn publish_profiles_folder(&self) -> Option<PathBuf> {
        non_empty(&self.publish_profiles_folder)
    }

    pub fn dotnet_path(&self) -> Option<PathBuf> {
        non_empty(&self.dotnet_path)
    }

    pub fn helper_path(&self) -> Option<PathBuf> {
        non_empty(&self.helper_path)
    }

    pub fn publish_grace(&self) -> std::time::Duration {
        std::time::Duration::from_secs(u64::from(
            self.publish_cancel_grace_seconds
                .clamp(MIN_PUBLISH_GRACE, MAX_PUBLISH_GRACE),
        ))
    }

    /// Records that the user said yes.
    pub fn accept(&mut self, app_version: &str) {
        self.consent = Some(Consent {
            accepted_at: chrono::Utc::now().to_rfc3339(),
            app_version: app_version.to_string(),
        });
    }
}

/// `<config>/SQLLY/dacpac.json`, beside the saved connections.
pub fn settings_path() -> PathBuf {
    if let Some(path) = std::env::var_os(SETTINGS_VARIABLE).filter(|v| !v.is_empty()) {
        return PathBuf::from(path);
    }
    dirs::config_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("SQLLY")
        .join("dacpac.json")
}

/// `<local data>/SQLLY/dacpac-components`: per machine, never synced.
pub fn default_components_folder() -> PathBuf {
    components_folder_in(&dirs::data_local_dir().unwrap_or_else(std::env::temp_dir))
}

/// The same below another base folder. "Clear all data" asks here too.
pub fn components_folder_in(data_local: &Path) -> PathBuf {
    data_local.join("SQLLY").join("dacpac-components")
}

fn non_empty(path: &Option<PathBuf>) -> Option<PathBuf> {
    path.as_ref()
        .filter(|path| !path.as_os_str().is_empty())
        .cloned()
}

fn with_slash(url: &str, fallback: &str) -> String {
    let url = url.trim();
    let url = if url.is_empty() { fallback } else { url };
    if url.ends_with('/') {
        url.to_string()
    } else {
        format!("{url}/")
    }
}
