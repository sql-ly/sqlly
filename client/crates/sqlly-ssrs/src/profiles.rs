//! Saved report servers. The file holds addresses and account names;
//! passwords are only in the OS credential store.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sqlly_core::ConnectionEnvironment;

use crate::error::{Result, SsrsError};
use crate::http::{Auth, TlsOptions};
use crate::library::Login;
use crate::ntlm::Account;
use crate::paths::sha256_hex;
use crate::plan::{SourceKey, SourceMapping, TargetMapping};
use crate::say;
use crate::secret::{Secret, SecretStore};
use crate::server::{Addresses, ConnectOptions, RemoteServer};
use crate::text::Text;

const FILE_NAME: &str = "report-servers.json";
const VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SignIn {
    /// NTLM, alone or inside Negotiate.
    #[default]
    Windows,
    Basic,
    Anonymous,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ServerProfile {
    pub id: String,
    pub name: String,
    /// Web service or web portal address.
    pub url: String,
    /// Only when it cannot be worked out from `url`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub portal_url: Option<String>,
    pub sign_in: SignIn,
    pub user_name: String,
    pub environment: ConnectionEnvironment,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ca_file: Option<PathBuf>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub accept_any_certificate: bool,
    /// The user accepted signing in over plain http:// to this server.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub allow_plain_auth: bool,
    /// SQL Server connection with the report server's database, for usage.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage_connection: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage_database: Option<String>,
    /// How data sources change when something is copied to this server.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mappings: Vec<SavedMapping>,
    /// Database server names to replace, `(from, to)`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub server_names: Vec<(String, String)>,
}

impl Default for ServerProfile {
    fn default() -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            name: String::new(),
            url: String::new(),
            portal_url: None,
            sign_in: SignIn::Windows,
            user_name: String::new(),
            environment: ConnectionEnvironment::Unset,
            ca_file: None,
            accept_any_certificate: false,
            allow_plain_auth: false,
            usage_connection: None,
            usage_database: None,
            mappings: Vec::new(),
            server_names: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedMapping {
    pub key: SourceKey,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connect_string: Option<String>,
    /// With a password in the credential store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_name: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub windows: bool,
}

impl ServerProfile {
    pub fn is_production(&self) -> bool {
        self.environment == ConnectionEnvironment::Production
    }

    pub fn password_account(&self) -> String {
        format!("report-server.{}", self.id)
    }

    /// Hashed: report paths can be longer than a credential store takes.
    pub fn mapping_account(&self, key: &SourceKey) -> String {
        let hash = sha256_hex(key.to_string().to_lowercase().as_bytes());
        format!("report-server.{}.source.{}", self.id, &hash[..24])
    }

    pub fn validate(&self) -> Result<()> {
        if self.name.trim().is_empty() {
            return Err(SsrsError::Invalid(say!(
                "errors.name_missing",
                "give the server a name"
            )));
        }
        Addresses::parse(&self.url, self.portal_url.as_deref())?;
        // This list is a plain file.
        let typed = self.mappings.iter().find(|m| {
            m.connect_string
                .as_deref()
                .is_some_and(|c| crate::rdl::redact_connect_string(c).1)
        });
        if let Some(mapping) = typed {
            return Err(SsrsError::Invalid(say!(
                "errors.mapping_password",
                "the connection string for {source} has a password in it. Leave it out and enter it as a login",
                source = mapping.key.to_string()
            )));
        }
        if self.sign_in != SignIn::Anonymous && self.user_name.trim().is_empty() {
            return Err(SsrsError::Invalid(say!(
                "errors.account_missing",
                "enter an account name"
            )));
        }
        Ok(())
    }

    /// Where this server is, in one spelling, to tell whether a saved server
    /// still points at the same place. `http` and `https` are not the same.
    pub fn address(&self) -> Result<String> {
        let now = Addresses::parse(&self.url, self.portal_url.as_deref())?;
        let usual = Addresses::parse(&self.url, None)?;
        // IIS does not tell upper and lower case apart.
        let [service, portal, guess] = [&now.service, &now.portal, &usual.portal]
            .map(|url| url.as_str().trim_end_matches('/').to_lowercase());
        Ok(if portal == guess {
            service
        } else {
            format!("{service} {portal}")
        })
    }

    /// What to say on every use of this server, in plain words.
    pub fn warnings(&self) -> Vec<Text> {
        let mut out = Vec::new();
        if self.accept_any_certificate {
            out.push(
                say!("warnings.certificate", "Certificate checks are off for this server. Someone in between could read or change everything"),
            );
        }
        let plain = Addresses::parse(&self.url, self.portal_url.as_deref())
            .is_ok_and(|a| a.service.scheme() == "http" || a.portal.scheme() == "http");
        match self.sign_in {
            SignIn::Basic if plain => out.push(
                say!("warnings.basic_http", "Your password travels unprotected, because this address is http://"),
            ),
            SignIn::Windows if plain => out.push(
                say!("warnings.windows_http", "Your Windows sign-in can be relayed by others on the network, because this address is http://"),
            ),
            _ => {}
        }
        out
    }

    pub fn connect(&self, password: Option<Secret>) -> Result<RemoteServer> {
        self.validate()?;
        let password = match self.sign_in {
            SignIn::Anonymous => Secret::default(),
            _ => password.ok_or_else(|| {
                SsrsError::Invalid(say!(
                    "errors.password_missing",
                    "enter the password for {name}",
                    name = self.name.as_str()
                ))
            })?,
        };
        RemoteServer::new(ConnectOptions {
            label: self.name.clone(),
            addresses: Addresses::parse(&self.url, self.portal_url.as_deref())?,
            auth: match self.sign_in {
                SignIn::Anonymous => Auth::Anonymous,
                SignIn::Basic => Auth::Basic {
                    user: self.user_name.clone(),
                    password,
                },
                SignIn::Windows => Auth::Windows(Account::parse(&self.user_name, password)),
            },
            tls: TlsOptions {
                ca_file: self.ca_file.clone(),
                accept_any_certificate: self.accept_any_certificate,
            },
            allow_plain_auth: self.allow_plain_auth,
        })
    }

    /// Connects with the saved password.
    pub fn open(&self, secrets: &dyn SecretStore) -> Result<RemoteServer> {
        let password = match self.sign_in {
            SignIn::Anonymous => None,
            _ => secrets.get(&self.password_account())?,
        };
        self.connect(password)
    }

    pub fn load_mapping(&self, secrets: &dyn SecretStore) -> Result<TargetMapping> {
        let mut sources = Vec::new();
        for saved in &self.mappings {
            let login = match &saved.user_name {
                None => None,
                Some(user_name) => {
                    secrets
                        .get(&self.mapping_account(&saved.key))?
                        .map(|password| Login {
                            user_name: user_name.clone(),
                            password,
                            windows: saved.windows,
                        })
                }
            };
            sources.push(SourceMapping {
                key: saved.key.clone(),
                connect_string: saved.connect_string.clone(),
                login,
            });
        }
        Ok(TargetMapping {
            sources,
            servers: self.server_names.clone(),
        })
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct File {
    version: u32,
    servers: Vec<ServerProfile>,
}

/// Reads and writes the list. Every change starts from the file as it is now,
/// so the app and the CLI do not undo each other.
#[derive(Debug, Clone)]
pub struct ProfileStore {
    path: PathBuf,
}

impl ProfileStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn default_location() -> Self {
        Self::new(data_folder().join(FILE_NAME))
    }

    /// Where the app keeps runs that did not finish.
    pub fn runs_folder(&self) -> PathBuf {
        self.path.with_file_name("report-runs")
    }

    pub fn list(&self) -> Result<Vec<ServerProfile>> {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let file: File = serde_json::from_slice(&bytes)
            .map_err(|e| SsrsError::Io(format!("{}: {e}", self.path.display())))?;
        if file.version > VERSION {
            return Err(SsrsError::Unsupported(say!(
                "errors.list_newer",
                "the saved report servers were written by a newer version of SQLly"
            )));
        }
        Ok(file.servers)
    }

    /// By id, or by name without regard to case.
    pub fn find(&self, name: &str) -> Result<ServerProfile> {
        self.list()?
            .into_iter()
            .find(|p| p.id == name || p.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| {
                SsrsError::Invalid(say!(
                    "errors.no_such_server",
                    "there is no saved report server named {name}",
                    name = name
                ))
            })
    }

    pub fn save(&self, profile: &ServerProfile) -> Result<()> {
        profile.validate()?;
        let mut servers = self.list()?;
        if servers
            .iter()
            .any(|p| p.id != profile.id && p.name.eq_ignore_ascii_case(&profile.name))
        {
            return Err(SsrsError::Invalid(say!(
                "errors.name_taken",
                "there already is a report server named {name}",
                name = profile.name.as_str()
            )));
        }
        match servers.iter_mut().find(|p| p.id == profile.id) {
            Some(slot) => *slot = profile.clone(),
            None => servers.push(profile.clone()),
        }
        self.write(servers)
    }

    /// Also forgets its passwords.
    pub fn remove(&self, id: &str, secrets: &dyn SecretStore) -> Result<()> {
        let mut servers = self.list()?;
        if let Some(at) = servers.iter().position(|p| p.id == id) {
            let profile = servers.remove(at);
            secrets.delete(&profile.password_account())?;
            for mapping in &profile.mappings {
                secrets.delete(&profile.mapping_account(&mapping.key))?;
            }
            self.write(servers)?;
        }
        Ok(())
    }

    fn write(&self, mut servers: Vec<ServerProfile>) -> Result<()> {
        servers.sort_by_key(|p| p.name.to_lowercase());
        let text = serde_json::to_string_pretty(&File {
            version: VERSION,
            servers,
        })
        .map_err(|e| SsrsError::Io(e.to_string()))?;
        crate::folder::write_atomic(&self.path, text.as_bytes())
    }
}

/// `SQLLY_REPORT_SERVERS_DIR`, or else `SQLLY` in a folder of the user's
/// profile. Everything report servers keep is below what this returns. Windows
/// takes the profile from the system, so there only the variable can move it.
fn base(moved: Option<OsString>, profile: Option<PathBuf>) -> PathBuf {
    match moved.filter(|folder| !folder.is_empty()) {
        Some(folder) => folder.into(),
        None => profile.unwrap_or_else(std::env::temp_dir).join("SQLLY"),
    }
}

fn moved() -> Option<OsString> {
    std::env::var_os("SQLLY_REPORT_SERVERS_DIR")
}

const STAGING: &str = "report-staging";

/// The saved servers, the runs that did not finish, and the backups.
pub fn data_folder() -> PathBuf {
    base(moved(), dirs::data_dir())
}

pub fn backup_folder() -> PathBuf {
    data_folder().join("report-backups")
}

pub fn staging_folder() -> PathBuf {
    base(moved(), dirs::cache_dir()).join(STAGING)
}

/// The usual staging folder, wherever the variable points. "Clear all data"
/// asks here, because a folder someone chose is not ours to remove.
pub fn staging_folder_in(cache: &Path) -> PathBuf {
    base(None, Some(cache.to_path_buf())).join(STAGING)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secret::MemorySecretStore;

    #[test]
    fn an_empty_variable_does_not_move_the_folders() {
        let profile = || Some(PathBuf::from("profile"));
        let usual = PathBuf::from("profile").join("SQLLY");
        assert_eq!(base(None, profile()), usual);
        assert_eq!(base(Some("".into()), profile()), usual);
        assert_eq!(base(Some("here".into()), profile()), PathBuf::from("here"));
    }

    fn profile(name: &str) -> ServerProfile {
        ServerProfile {
            name: name.into(),
            url: "https://reports/ReportServer".into(),
            user_name: "CORP\\ada".into(),
            ..ServerProfile::default()
        }
    }

    #[test]
    fn passwords_stay_out_of_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = ProfileStore::new(dir.path().join("sub/servers.json"));
        let secrets = MemorySecretStore::default();
        let mut p = profile("Prod");
        let key = SourceKey::shared("/Data/Sales");
        p.mappings = vec![SavedMapping {
            key: key.clone(),
            connect_string: None,
            user_name: Some("svc".into()),
            windows: false,
        }];
        secrets
            .set(&p.password_account(), &Secret::new("hunter2"))
            .unwrap();
        secrets
            .set(&p.mapping_account(&key), &Secret::new("hunter3"))
            .unwrap();
        store.save(&p).unwrap();
        let text = std::fs::read_to_string(dir.path().join("sub/servers.json")).unwrap();
        assert!(!text.contains("hunter"));

        let loaded = store.find("prod").unwrap();
        assert_eq!(loaded, p);
        let mapping = loaded.load_mapping(&secrets).unwrap();
        assert_eq!(mapping.password(&key), Some(&Secret::new("hunter3")));

        store.remove(&p.id, &secrets).unwrap();
        assert!(store.list().unwrap().is_empty());
        assert_eq!(secrets.get(&p.password_account()).unwrap(), None);
        assert_eq!(secrets.get(&p.mapping_account(&key)).unwrap(), None);
    }

    #[test]
    fn names_are_unique_and_required() {
        let dir = tempfile::tempdir().unwrap();
        let store = ProfileStore::new(dir.path().join("s.json"));
        store.save(&profile("A")).unwrap();
        assert!(store.save(&profile("a")).is_err());
        assert!(store.save(&profile(" ")).is_err());
    }

    #[test]
    fn risky_settings_are_said_out_loud() {
        let mut p = profile("A");
        assert!(p.warnings().is_empty());
        p.accept_any_certificate = true;
        p.url = "http://reports/ReportServer".into();
        assert_eq!(p.warnings().len(), 2);
        assert!(matches!(
            p.connect(Some(Secret::new("x"))).unwrap_err(),
            SsrsError::InsecureAuth { .. }
        ));
    }
}
