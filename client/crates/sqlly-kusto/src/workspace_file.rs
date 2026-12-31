//! One file that carries query tabs, the connections they use and saved
//! queries to another computer or person. A query set is the same file with
//! tabs only.
//!
//! The format has no field for a password, key, token or connection string,
//! so a secret cannot be written by mistake.

use serde::{Deserialize, Serialize};
use sqlly_core::{AuthenticationType, ConnectionProfile, ConnectionRoute, DatabaseType};
#[cfg(not(target_arch = "wasm32"))]
use sqlly_core::{ImportedConnection, KustoEndpoint, ParsedConnectionUrl};

pub const FORMAT: &str = "sqlly-workspace";
pub const VERSION: u32 = 1;
/// Ends the name of every file written.
pub const FILE_SUFFIX: &str = "sqlly-workspace.json";
/// Larger files are refused before they are read into memory.
pub const MAX_FILE_BYTES: u64 = 32 * 1024 * 1024;
pub const MAX_TABS: usize = 200;
pub const MAX_CONNECTIONS: usize = 1_000;
pub const MAX_SAVED_QUERIES: usize = 5_000;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct WorkspaceFile {
    pub format: String,
    pub version: u32,
    #[serde(default)]
    pub tabs: Vec<FileTab>,
    #[serde(default)]
    pub connections: Vec<FileConnection>,
    #[serde(default)]
    pub saved_queries: Vec<FileQuery>,
}

impl Default for WorkspaceFile {
    fn default() -> Self {
        Self {
            format: FORMAT.to_string(),
            version: VERSION,
            tabs: Vec::new(),
            connections: Vec::new(),
            saved_queries: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct FileTab {
    pub title: String,
    pub text: String,
    /// Key of a [`FileConnection`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SignIn {
    Entra,
    Integrated,
    /// A user name and a password the person types again.
    #[default]
    Login,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct FileConnection {
    pub key: String,
    pub name: String,
    pub engine: DatabaseType,
    pub server: String,
    pub port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default)]
    pub sign_in: SignIn,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default)]
    pub encrypt: bool,
    #[serde(default)]
    pub trust_server_certificate: bool,
    #[serde(default)]
    pub read_only: bool,
    /// Reached through a tunnel or relay, which the file does not describe. The
    /// address then names a server only the far end can see.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tunnel: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct FileQuery {
    /// Folder below the library, `/` between parts.
    #[serde(default)]
    pub folder: String,
    pub name: String,
    /// `kql` or `sql`.
    #[serde(default)]
    pub language: String,
    /// The file as the library holds it, header line included.
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum WorkspaceFileError {
    #[error("this is not a SQLLY workspace file")]
    NotAWorkspace,
    #[error("the file was written by a newer SQLLY (format {0})")]
    Newer(u32),
    #[error("the file holds more than SQLLY opens at once")]
    TooMuch,
}

impl FileConnection {
    /// Copies named fields one by one: a field added to the profile later is
    /// left out until someone decides it is safe to share.
    pub fn of(profile: &ConnectionProfile) -> Self {
        let (sign_in, user) = match &profile.authentication {
            AuthenticationType::EntraBrowser | AuthenticationType::EntraDeviceCode => {
                (SignIn::Entra, None)
            }
            AuthenticationType::Integrated => (SignIn::Integrated, None),
            AuthenticationType::SqlLogin { username, .. } => {
                (SignIn::Login, Some(username.clone()))
            }
            _ => (SignIn::Login, None),
        };
        Self {
            key: profile.id.0.to_string(),
            name: profile.name.clone(),
            engine: profile.database_type,
            server: without_user_info(&profile.server),
            port: profile.port,
            database: profile.database.clone().filter(|d| !d.is_empty()),
            project: profile.project.clone(),
            sign_in,
            user: user.filter(|u| !u.is_empty()),
            encrypt: profile.encrypt,
            trust_server_certificate: profile.trust_server_certificate,
            read_only: profile.selects_only(),
            tunnel: has_tunnel(profile),
        }
    }

    /// The same server as `profile`, so a tab reuses a saved connection. Behind
    /// a tunnel `localhost` can be any server, so the name must agree too.
    pub fn is_same_server(&self, profile: &ConnectionProfile) -> bool {
        let trim = |server: &str| {
            without_user_info(server.trim())
                .trim_end_matches('/')
                .to_ascii_lowercase()
        };
        self.engine == profile.database_type
            && self.port == profile.port
            && trim(&self.server) == trim(&profile.server)
            && self.tunnel == has_tunnel(profile)
            && (!self.tunnel || self.name == profile.name)
    }

    /// `None` for an Azure Data Explorer address that may not receive a
    /// sign-in token: a shared file must not add one under a friendly name.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn to_import(&self) -> Option<ImportedConnection> {
        if self.server.trim().is_empty() {
            return None;
        }
        if self.engine == DatabaseType::Kusto {
            KustoEndpoint::parse(&self.server)
                .ok()
                .filter(|endpoint| endpoint.local || endpoint.accepts_token())?;
        }
        Some(ImportedConnection {
            name: self.name.clone(),
            parsed: ParsedConnectionUrl {
                engine: self.engine,
                server: self.server.clone(),
                port: Some(self.port),
                database: self.database.clone(),
                username: self.user.clone(),
                encrypt: Some(self.encrypt),
                trust_server_certificate: Some(self.trust_server_certificate),
                integrated_security: self.sign_in == SignIn::Integrated,
                ..Default::default()
            },
            group: self.project.clone().filter(|p| !p.trim().is_empty()),
            environment: Default::default(),
            read_only: self.read_only,
            had_password: false,
            has_ssh_handler: false,
            ssh_tunnel: None,
            entra: self.sign_in == SignIn::Entra,
            group_color: None,
        })
    }
}

fn has_tunnel(profile: &ConnectionProfile) -> bool {
    profile.ssh_tunnel.is_some()
        || profile.tunnel_profile.is_some()
        || profile.transport.ssh.is_some()
        || profile.route != ConnectionRoute::Direct
}

/// `scheme://user:password@host` without the part before `@`, and without a
/// query string, which can carry a token.
fn without_user_info(server: &str) -> String {
    let Some((scheme, rest)) = server.split_once("://") else {
        return server.to_string();
    };
    let rest = rest.split(['?', '#']).next().unwrap_or_default();
    let (authority, path) = match rest.find('/') {
        Some(at) => rest.split_at(at),
        None => (rest, ""),
    };
    let host = authority.rsplit('@').next().unwrap_or_default();
    format!("{scheme}://{host}{path}")
}

impl WorkspaceFile {
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_default()
    }

    pub fn parse(text: &str) -> Result<Self, WorkspaceFileError> {
        #[derive(Deserialize)]
        struct Head {
            format: String,
            version: u32,
        }
        let text = text.trim_start_matches('\u{feff}');
        // The head first: a newer version may have a body this cannot read.
        let head: Head =
            serde_json::from_str(text).map_err(|_| WorkspaceFileError::NotAWorkspace)?;
        if head.format != FORMAT {
            return Err(WorkspaceFileError::NotAWorkspace);
        }
        if head.version > VERSION {
            return Err(WorkspaceFileError::Newer(head.version));
        }
        let file: Self =
            serde_json::from_str(text).map_err(|_| WorkspaceFileError::NotAWorkspace)?;
        if file.tabs.len() > MAX_TABS
            || file.connections.len() > MAX_CONNECTIONS
            || file.saved_queries.len() > MAX_SAVED_QUERIES
        {
            return Err(WorkspaceFileError::TooMuch);
        }
        Ok(file)
    }

    pub fn connection(&self, key: Option<&str>) -> Option<&FileConnection> {
        let key = key?;
        self.connections.iter().find(|c| c.key == key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connection(engine: DatabaseType, server: &str) -> FileConnection {
        FileConnection {
            key: "k".to_string(),
            name: "Prod".to_string(),
            engine,
            server: server.to_string(),
            port: 443,
            database: Some("Logs".to_string()),
            project: None,
            sign_in: SignIn::Entra,
            user: None,
            encrypt: true,
            trust_server_certificate: false,
            read_only: true,
            tunnel: false,
        }
    }

    #[test]
    fn a_file_reads_back_and_a_foreign_one_does_not() {
        let file = WorkspaceFile {
            tabs: vec![FileTab {
                title: "a".to_string(),
                text: "Logs\n| count".to_string(),
                connection: Some("k".to_string()),
                database: None,
            }],
            connections: vec![connection(
                DatabaseType::Kusto,
                "https://help.kusto.windows.net",
            )],
            ..WorkspaceFile::default()
        };
        let read = WorkspaceFile::parse(&file.to_json()).unwrap();
        assert_eq!(read, file);
        assert_eq!(read.connection(Some("k")).unwrap().name, "Prod");
        assert_eq!(
            WorkspaceFile::parse("{\"tabs\":[]}"),
            Err(WorkspaceFileError::NotAWorkspace)
        );
        assert_eq!(
            WorkspaceFile::parse(r#"{"format":"sqlly-workspace","version":9,"tabs":{"new":1}}"#),
            Err(WorkspaceFileError::Newer(9))
        );
    }

    #[test]
    fn a_shared_file_cannot_add_a_cluster_that_would_collect_tokens() {
        let good = connection(DatabaseType::Kusto, "https://help.kusto.windows.net");
        let imported = good.to_import().unwrap();
        assert!(imported.entra && imported.read_only);
        assert!(
            connection(DatabaseType::Kusto, "https://kusto.evil.example")
                .to_import()
                .is_none()
        );
        assert!(
            connection(DatabaseType::Postgres, " ")
                .to_import()
                .is_none()
        );
    }

    #[test]
    fn a_tab_does_not_open_on_another_server_behind_a_tunnel() {
        let mut saved = ConnectionProfile::sql_login(
            "Prod",
            "localhost",
            "app",
            sqlly_core::SecretRef::empty_in_memory(),
        );
        saved.database_type = DatabaseType::Postgres;
        let mut local = connection(DatabaseType::Postgres, "localhost");
        local.port = saved.port;
        assert!(local.is_same_server(&saved));

        saved.tunnel_profile = Some(uuid::Uuid::from_u128(1));
        assert!(!local.is_same_server(&saved));
        let shared = FileConnection::of(&saved);
        assert!(shared.tunnel && shared.is_same_server(&saved));
        saved.name = "Prod 2".into();
        assert!(!shared.is_same_server(&saved));
    }

    #[test]
    fn an_address_loses_its_credentials() {
        assert_eq!(
            without_user_info("https://me:s3cret@host:8123/db?token=abc"),
            "https://host:8123/db"
        );
        assert_eq!(without_user_info("host\\SQL2022"), "host\\SQL2022");
    }
}
