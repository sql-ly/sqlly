//! Publish profiles: named sets of publish options kept as standard
//! `.publish.xml` files, the format SSDT, Visual Studio, Azure Data Studio and
//! `SqlPackage /Profile:` read and write.
//!
//! A profile never holds a password: the connection string written names the
//! server only, a password read from someone else's profile is ignored (the
//! saved connection's sign-in is used), and SQLCMD variables whose names look
//! like secrets are not saved. Properties SQLLY does not apply are kept when a
//! profile is saved again and listed so the user sees they have no effect.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use sqlly_core::DisplayMessage;
use sqlly_core::connection::ConnectionProfile;

use super::error::{DacpacError, DacpacErrorKind};
use super::protocol::DeployOptions;

pub const PROFILE_EXTENSION: &str = ".publish.xml";
const MSBUILD_NAMESPACE: &str = "http://schemas.microsoft.com/developer/msbuild/2003";
/// A profile is a few kilobytes; anything far larger is not one.
const MAX_PROFILE_BYTES: u64 = 4 * 1024 * 1024;

/// One deploy switch and the DacFx property that holds it. Absent properties
/// take DacFx's default, because SSDT writes only the ones that differ.
struct Property {
    name: &'static str,
    dacfx_default: bool,
    get: fn(&DeployOptions) -> bool,
    set: fn(&mut DeployOptions, bool),
}

macro_rules! property {
    ($name:literal, $default:literal, $field:ident) => {
        Property {
            name: $name,
            dacfx_default: $default,
            get: |options| options.$field,
            set: |options, on| options.$field = on,
        }
    };
}

const PROPERTIES: &[Property] = &[
    property!("BlockOnPossibleDataLoss", true, block_on_possible_data_loss),
    property!("DropObjectsNotInSource", false, drop_objects_not_in_source),
    property!(
        "IncludeTransactionalScripts",
        false,
        include_transactional_scripts
    ),
    property!("BackupDatabaseBeforeChanges", false, backup_before_changes),
    property!("IgnorePermissions", false, ignore_permissions),
    property!("IgnoreRoleMembership", false, ignore_role_membership),
    property!(
        "IgnoreExtendedProperties",
        false,
        ignore_extended_properties
    ),
    property!("IgnoreWhitespace", true, ignore_whitespace),
    property!("IgnoreComments", false, ignore_comments),
    property!("IgnoreColumnOrder", false, ignore_column_order),
    property!(
        "AllowIncompatiblePlatform",
        false,
        allow_incompatible_platform
    ),
    property!("GenerateSmartDefaults", false, generate_smart_defaults),
];

/// The DacFx names of the publish options SQLLY reads and writes, as in a
/// `.publish.xml`; `sqlly-cli --option` takes the same names.
pub fn option_names() -> impl Iterator<Item = &'static str> {
    PROPERTIES
        .iter()
        .map(|property| property.name)
        .chain(std::iter::once(KEEP_SECURITY_OPTION))
}

/// Sets one publish option by its DacFx name, ignoring case. `false` when the
/// name is not one SQLLY knows.
pub fn set_option(options: &mut DeployOptions, name: &str, on: bool) -> bool {
    if let Some(property) = PROPERTIES
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case(name))
    {
        (property.set)(options, on);
        return true;
    }
    if name.eq_ignore_ascii_case(KEEP_SECURITY_OPTION)
        || SECURITY_DO_NOT_DROP
            .iter()
            .any(|p| p.eq_ignore_ascii_case(name))
    {
        options.keep_security_objects = on;
        return true;
    }
    false
}

/// Every option SQLLY reads and writes, by its DacFx name, with its value.
pub fn option_values(options: &DeployOptions) -> Vec<(&'static str, bool)> {
    PROPERTIES
        .iter()
        .map(|property| (property.name, (property.get)(options)))
        .chain(std::iter::once((
            KEEP_SECURITY_OPTION,
            options.keep_security_objects,
        )))
        .collect()
}

/// One name for the whole DoNotDrop list below.
const KEEP_SECURITY_OPTION: &str = "DoNotDropSecurityObjects";

/// "Keep users, roles and permissions" is DacFx's DoNotDrop list for them.
const SECURITY_DO_NOT_DROP: &[&str] = &[
    "DoNotDropUsers",
    "DoNotDropDatabaseRoles",
    "DoNotDropApplicationRoles",
    "DoNotDropRoleMembership",
    "DoNotDropPermissions",
];

/// Read and written by SQLLY itself rather than as an option.
const MANAGED: &[&str] = &[
    "TargetDatabaseName",
    "TargetConnectionString",
    "ProfileVersionNumber",
];

/// A saved set of publish options, optionally tied to a server and database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishProfile {
    /// The file name without `.publish.xml`.
    pub name: String,
    pub target_database: Option<String>,
    /// The server the profile was saved for: host and port only.
    pub target_server: Option<TargetServer>,
    pub options: DeployOptions,
    /// Properties in the file that SQLLY does not apply. Kept on save.
    pub unsupported: Vec<(String, String)>,
    /// The file's connection string carried a password, which was ignored.
    pub had_credentials: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetServer {
    pub host: String,
    pub port: Option<u16>,
}

impl TargetServer {
    pub fn of(profile: &ConnectionProfile) -> Self {
        Self {
            host: profile.server.trim().to_string(),
            port: Some(profile.port),
        }
    }

    /// Whether a saved connection reaches this server. Host names compare
    /// without case; a profile without a port matches any.
    pub fn matches(&self, profile: &ConnectionProfile) -> bool {
        profile.server.trim().eq_ignore_ascii_case(&self.host)
            && self.port.is_none_or(|port| port == profile.port)
    }
}

/// What saving left out on purpose.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SaveReport {
    /// SQLCMD variables whose names look like secrets: asked for at publish.
    pub withheld_variables: Vec<String>,
}

impl PublishProfile {
    pub fn new(name: &str, options: DeployOptions) -> Self {
        Self {
            name: name.trim().to_string(),
            target_database: None,
            target_server: None,
            options,
            unsupported: Vec::new(),
            had_credentials: false,
        }
    }

    /// Reads a `.publish.xml` document.
    pub fn parse(name: &str, xml: &str) -> Result<Self, DacpacError> {
        let document = roxmltree::Document::parse(xml).map_err(|error| {
            invalid(
                DisplayMessage::new(
                    "services.dacpac.profile_not_xml",
                    format!("the file is not valid XML ({error})"),
                )
                .with_arg("error", error.to_string()),
            )
        })?;
        let root = document.root_element();
        if root.tag_name().name() != "Project" {
            return Err(invalid(DisplayMessage::new(
                "services.dacpac.profile_not_msbuild",
                "it is not an MSBuild publish profile",
            )));
        }
        let mut properties: Vec<(String, String)> = Vec::new();
        let mut variables = BTreeMap::new();
        for group in root.children().filter(|n| n.is_element()) {
            match group.tag_name().name() {
                "PropertyGroup" => {
                    for property in group.children().filter(|n| n.is_element()) {
                        let value = property.text().unwrap_or_default().trim().to_string();
                        properties.push((property.tag_name().name().to_string(), value));
                    }
                }
                "ItemGroup" => {
                    for item in group.children().filter(|n| n.is_element()) {
                        if item.tag_name().name() != "SqlCmdVariable" {
                            continue;
                        }
                        let Some(variable) = item.attribute("Include") else {
                            continue;
                        };
                        let value = item
                            .children()
                            .find(|n| {
                                n.has_tag_name((MSBUILD_NAMESPACE, "Value"))
                                    || n.tag_name().name() == "Value"
                            })
                            .and_then(|n| n.text())
                            .unwrap_or_default();
                        variables.insert(variable.trim().to_string(), value.to_string());
                    }
                }
                _ => {}
            }
        }

        let mut options = DeployOptions {
            variables,
            ..dacfx_defaults()
        };
        let mut profile = Self::new(name, DeployOptions::default());
        let mut security_kept: Option<bool> = None;
        for (key, value) in properties {
            if let Some(property) = PROPERTIES
                .iter()
                .find(|p| p.name.eq_ignore_ascii_case(&key))
            {
                (property.set)(&mut options, boolean(&key, &value)?);
            } else if SECURITY_DO_NOT_DROP
                .iter()
                .any(|p| p.eq_ignore_ascii_case(&key))
            {
                let kept = boolean(&key, &value)?;
                security_kept = Some(security_kept.unwrap_or(true) && kept);
            } else if key.eq_ignore_ascii_case("TargetDatabaseName") {
                profile.target_database = Some(value).filter(|v| !v.is_empty());
            } else if key.eq_ignore_ascii_case("TargetConnectionString") {
                let (server, credentials) = read_connection_string(&value);
                profile.target_server = server;
                profile.had_credentials = credentials;
            } else if secret_property(&key) {
                // Never kept, shown or written back.
                profile.had_credentials = true;
            } else if !MANAGED.iter().any(|m| m.eq_ignore_ascii_case(&key)) {
                profile.unsupported.push((key, value));
            }
        }
        // A profile without the DoNotDrop list keeps them: DacFx never drops
        // users or permissions unless DropObjectsNotInSource is on, and SQLLY's
        // switch is the cautious reading of that.
        options.keep_security_objects = security_kept.unwrap_or(true);
        profile.options = options;
        Ok(profile)
    }

    /// The document SQLLY writes: every option explicitly, so DacFx's defaults
    /// never decide, and no secret.
    pub fn to_xml(&self) -> (String, SaveReport) {
        let mut report = SaveReport::default();
        let mut out = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n");
        out.push_str(&format!(
            "<Project ToolsVersion=\"Current\" xmlns=\"{MSBUILD_NAMESPACE}\">\n  <PropertyGroup>\n"
        ));
        let mut line = |name: &str, value: &str| {
            out.push_str(&format!("    <{name}>{}</{name}>\n", escape(value)));
        };
        if let Some(database) = &self.target_database {
            line("TargetDatabaseName", database);
        }
        if let Some(server) = &self.target_server {
            let source = match server.port {
                Some(port) => format!("{},{port}", server.host),
                None => server.host.clone(),
            };
            // Only where to connect: SQLLY signs in with the saved connection.
            line("TargetConnectionString", &format!("Data Source={source}"));
        }
        for property in PROPERTIES {
            line(
                property.name,
                if (property.get)(&self.options) {
                    "True"
                } else {
                    "False"
                },
            );
        }
        for name in SECURITY_DO_NOT_DROP {
            line(
                name,
                if self.options.keep_security_objects {
                    "True"
                } else {
                    "False"
                },
            );
        }
        for (name, value) in &self.unsupported {
            if is_xml_name(name) && !secret_property(name) {
                line(name, value);
            }
        }
        line("ProfileVersionNumber", "1");
        out.push_str("  </PropertyGroup>\n  <ItemGroup>\n");
        for (name, value) in &self.options.variables {
            if looks_secret(name) {
                report.withheld_variables.push(name.clone());
                continue;
            }
            out.push_str(&format!(
                "    <SqlCmdVariable Include=\"{}\">\n      <Value>{}</Value>\n    </SqlCmdVariable>\n",
                escape(name),
                escape(value)
            ));
        }
        out.push_str("  </ItemGroup>\n</Project>\n");
        (out, report)
    }

    /// Whether this profile was saved for `connection` (and, when it names
    /// one, `database`).
    pub fn applies_to(&self, connection: &ConnectionProfile, database: Option<&str>) -> bool {
        self.target_server
            .as_ref()
            .is_some_and(|server| server.matches(connection))
            && match (&self.target_database, database) {
                (Some(saved), Some(database)) => saved.eq_ignore_ascii_case(database),
                _ => true,
            }
    }
}

/// The values DacFx uses for a property a profile does not mention.
fn dacfx_defaults() -> DeployOptions {
    let mut options = DeployOptions::default();
    for property in PROPERTIES {
        (property.set)(&mut options, property.dacfx_default);
    }
    options
}

fn boolean(key: &str, value: &str) -> Result<bool, DacpacError> {
    match value.to_ascii_lowercase().as_str() {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(invalid(
            DisplayMessage::new(
                "services.dacpac.profile_not_boolean",
                format!("{key} must be True or False, not {value}"),
            )
            .with_arg("property", key)
            .with_arg("value", value),
        )),
    }
}

/// The host and port of an ADO.NET connection string, and whether it also
/// carried a password. Nothing else in it is kept.
fn read_connection_string(text: &str) -> (Option<TargetServer>, bool) {
    let mut server = None;
    let mut credentials = false;
    for part in text.split(';') {
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase().replace(' ', "");
        let value = value.trim();
        match key.as_str() {
            "datasource" | "server" | "address" | "addr" | "networkaddress" => {
                let value = value.strip_prefix("tcp:").unwrap_or(value);
                let (host, port) = match value.rsplit_once(',') {
                    Some((host, port)) => (host, port.trim().parse().ok()),
                    None => (value, None),
                };
                if !host.trim().is_empty() {
                    server = Some(TargetServer {
                        host: host.trim().to_string(),
                        port,
                    });
                }
            }
            "password" | "pwd" => credentials |= !value.is_empty(),
            _ => {}
        }
    }
    (server, credentials)
}

/// Profile properties SQLLY does not manage but whose names say they hold a
/// secret, such as a hand-added password or a second connection string.
fn secret_property(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    [
        "password",
        "passwd",
        "pwd",
        "secret",
        "token",
        "credential",
        "connectionstring",
    ]
    .iter()
    .any(|word| name.contains(word))
}

/// SQLCMD variables whose names say they carry a secret.
pub fn looks_secret(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    [
        "password",
        "passwd",
        "pwd",
        "secret",
        "token",
        "apikey",
        "api_key",
        "credential",
        "connectionstring",
    ]
    .iter()
    .any(|word| name.contains(word))
        || name.ends_with("key")
}

fn is_xml_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn invalid(reason: DisplayMessage) -> DacpacError {
    DacpacError::new(
        DacpacErrorKind::InvalidRequest,
        DisplayMessage::new(
            "services.dacpac.profile_invalid",
            format!(
                "This publish profile cannot be used: {}.",
                reason.fallback()
            ),
        )
        .with_message_arg("reason", reason),
    )
}

fn io_error(error: &std::io::Error) -> DacpacError {
    let detail = error.to_string();
    DacpacError::new(
        DacpacErrorKind::Io,
        super::error::describe(DacpacErrorKind::Io, &detail),
    )
}

/// The folder of saved profiles. The app and `sqlly-cli` share it.
#[derive(Debug, Clone)]
pub struct ProfileLibrary {
    folder: PathBuf,
}

impl ProfileLibrary {
    /// `<config>/SQLLY/publish-profiles`, next to the saved connections, or
    /// the folder `SQLLY_PUBLISH_PROFILES_DIR` names (CI, tests), or the one
    /// chosen in Settings ▸ DACPAC.
    pub fn standard() -> Self {
        if let Some(folder) =
            std::env::var_os("SQLLY_PUBLISH_PROFILES_DIR").filter(|v| !v.is_empty())
        {
            return Self::at(PathBuf::from(folder));
        }
        if let Some(folder) = super::components::DacpacSettings::load().publish_profiles_folder() {
            return Self::at(folder);
        }
        Self::at(
            dirs::config_dir()
                .unwrap_or_else(std::env::temp_dir)
                .join("SQLLY")
                .join("publish-profiles"),
        )
    }

    pub fn at(folder: PathBuf) -> Self {
        Self { folder }
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// Every profile in the folder, by name. Files that cannot be read are
    /// listed with their error so they can be fixed or removed.
    pub fn list(&self) -> Vec<(String, Result<PublishProfile, DacpacError>)> {
        let Ok(entries) = std::fs::read_dir(&self.folder) else {
            return Vec::new();
        };
        let mut profiles: Vec<_> = entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let file = entry.file_name().to_string_lossy().into_owned();
                let name = file.strip_suffix(PROFILE_EXTENSION)?.to_string();
                (!name.is_empty() && entry.path().is_file()).then(|| {
                    let profile = read_file(&entry.path(), &name);
                    (name, profile)
                })
            })
            .collect();
        profiles.sort_by_key(|(name, _)| name.to_lowercase());
        profiles
    }

    pub fn path_of(&self, name: &str) -> Result<PathBuf, DacpacError> {
        validate_profile_name(name)?;
        Ok(self
            .folder
            .join(format!("{}{PROFILE_EXTENSION}", name.trim())))
    }

    /// A saved profile by name, or any `.publish.xml` file by path.
    pub fn load(&self, name_or_path: &str) -> Result<PublishProfile, DacpacError> {
        let path = Path::new(name_or_path);
        if name_or_path.ends_with(PROFILE_EXTENSION) || path.components().count() > 1 {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy())
                .unwrap_or_default()
                .trim_end_matches(PROFILE_EXTENSION)
                .to_string();
            return read_file(path, &name);
        }
        read_file(&self.path_of(name_or_path)?, name_or_path.trim())
    }

    /// Writes the profile under its name. Replaces an existing one only when
    /// `replace` says the user agreed to.
    pub fn save(&self, profile: &PublishProfile, replace: bool) -> Result<SaveReport, DacpacError> {
        let path = self.path_of(&profile.name)?;
        if path.exists() && !replace {
            let detail = path.display().to_string();
            return Err(DacpacError::new(
                DacpacErrorKind::OutputExists,
                super::error::describe(DacpacErrorKind::OutputExists, &detail),
            ));
        }
        std::fs::create_dir_all(&self.folder).map_err(|e| io_error(&e))?;
        let (xml, report) = profile.to_xml();
        write_replacing(&path, xml.as_bytes()).map_err(|e| io_error(&e))?;
        Ok(report)
    }

    pub fn delete(&self, name: &str) -> Result<(), DacpacError> {
        std::fs::remove_file(self.path_of(name)?).map_err(|e| io_error(&e))
    }
}

fn read_file(path: &Path, name: &str) -> Result<PublishProfile, DacpacError> {
    let size = std::fs::metadata(path).map_err(|e| io_error(&e))?.len();
    if size > MAX_PROFILE_BYTES {
        return Err(invalid(DisplayMessage::new(
            "services.dacpac.profile_too_large",
            "the file is too large to be a publish profile",
        )));
    }
    let bytes = std::fs::read(path).map_err(|e| io_error(&e))?;
    let text = String::from_utf8_lossy(&bytes);
    PublishProfile::parse(name, text.trim_start_matches('\u{feff}'))
}

/// Written beside the target and renamed over it, so a crash never leaves
/// half a profile.
fn write_replacing(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let partial = path.with_file_name(format!(".{}.partial", uuid::Uuid::new_v4().simple()));
    std::fs::write(&partial, bytes)?;
    std::fs::rename(&partial, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&partial);
    })
}

/// A name that makes one file in the profiles folder and nothing else.
pub fn validate_profile_name(name: &str) -> Result<(), DacpacError> {
    let name = name.trim();
    let bad = name.is_empty()
        || name.len() > 100
        || name.starts_with('.')
        || name.chars().any(|c| {
            c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        });
    if bad {
        return Err(DacpacError::new(
            DacpacErrorKind::InvalidRequest,
            DisplayMessage::new(
                "services.dacpac.profile_name_invalid",
                "Enter a profile name without slashes, colons or other characters file names cannot have.",
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_are_set_by_their_dacfx_name() {
        let mut options = DeployOptions::default();
        assert!(set_option(&mut options, "blockonpossibledataloss", false));
        assert!(!options.block_on_possible_data_loss);
        assert!(set_option(&mut options, "DoNotDropUsers", false));
        assert!(!options.keep_security_objects);
        assert!(set_option(&mut options, "DoNotDropSecurityObjects", true));
        assert!(options.keep_security_objects);
        assert!(!set_option(&mut options, "TargetConnectionString", true));
        assert!(option_names().any(|name| name == "DropObjectsNotInSource"));
    }

    const SSDT: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<Project ToolsVersion="Current" xmlns="http://schemas.microsoft.com/developer/msbuild/2003">
  <PropertyGroup>
    <IncludeCompositeObjects>True</IncludeCompositeObjects>
    <TargetDatabaseName>Shop</TargetDatabaseName>
    <DeployScriptFileName>Shop.sql</DeployScriptFileName>
    <TargetConnectionString>Data Source=tcp:db.example.com,1444;Integrated Security=False;User ID=sa;Password=hunter2;Encrypt=True</TargetConnectionString>
    <DropObjectsNotInSource>True</DropObjectsNotInSource>
    <DoNotDropUsers>True</DoNotDropUsers>
    <DoNotDropPermissions>False</DoNotDropPermissions>
    <ProfileVersionNumber>1</ProfileVersionNumber>
  </PropertyGroup>
  <ItemGroup>
    <SqlCmdVariable Include="Env">
      <Value>prod</Value>
    </SqlCmdVariable>
  </ItemGroup>
</Project>"#;

    #[test]
    fn an_ssdt_profile_reads_with_dacfx_defaults_and_no_password() {
        let profile = PublishProfile::parse("shop", SSDT).expect("profile");
        assert_eq!(profile.target_database.as_deref(), Some("Shop"));
        assert_eq!(
            profile.target_server,
            Some(TargetServer {
                host: "db.example.com".into(),
                port: Some(1444)
            })
        );
        assert!(profile.had_credentials);
        assert!(profile.options.drop_objects_not_in_source);
        // DacFx's defaults, not SQLLY's, for what the file leaves out.
        assert!(!profile.options.ignore_permissions);
        assert!(!profile.options.include_transactional_scripts);
        assert!(profile.options.block_on_possible_data_loss);
        // One DoNotDrop switched off: permissions can be dropped.
        assert!(!profile.options.keep_security_objects);
        assert_eq!(profile.options.variables["Env"], "prod");
        assert_eq!(
            profile.unsupported,
            [
                ("IncludeCompositeObjects".to_string(), "True".to_string()),
                ("DeployScriptFileName".to_string(), "Shop.sql".to_string())
            ]
        );
    }

    #[test]
    fn saving_writes_every_option_and_no_secret() {
        let mut profile = PublishProfile::parse("shop", SSDT).expect("profile");
        profile
            .options
            .variables
            .insert("DbPassword".into(), "letmein".into());
        let (xml, report) = profile.to_xml();
        assert!(
            !xml.contains("hunter2") && !xml.contains("letmein"),
            "{xml}"
        );
        assert!(!xml.contains("User ID"));
        assert_eq!(report.withheld_variables, ["DbPassword"]);
        assert!(xml.contains(
            "<TargetConnectionString>Data Source=db.example.com,1444</TargetConnectionString>"
        ));
        assert!(xml.contains("<IgnoreWhitespace>True</IgnoreWhitespace>"));
        assert!(xml.contains("<IncludeCompositeObjects>True</IncludeCompositeObjects>"));

        let again = PublishProfile::parse("shop", &xml).expect("round trip");
        assert_eq!(again.options.variables.get("DbPassword"), None);
        assert_eq!(again.options.variables["Env"], "prod");
        assert_eq!(
            DeployOptions {
                variables: again.options.variables.clone(),
                ..profile.options.clone()
            },
            again.options
        );
        assert!(!again.had_credentials);
    }

    #[test]
    fn unknown_properties_that_look_secret_are_dropped() {
        let xml = SSDT.replace(
            "<TargetDatabaseName>",
            "<AzurePassword>hunter3</AzurePassword><SourceConnectionString>Server=x;Password=p4</SourceConnectionString><TargetDatabaseName>",
        );
        let profile = PublishProfile::parse("shop", &xml).expect("profile");
        assert!(profile.had_credentials);
        assert!(
            profile
                .unsupported
                .iter()
                .all(|(name, _)| !secret_property(name)),
            "{:?}",
            profile.unsupported
        );
        let (written, _) = profile.to_xml();
        assert!(
            !written.contains("hunter3") && !written.contains("p4"),
            "{written}"
        );
    }

    #[test]
    fn a_round_trip_keeps_every_switch() {
        for property in PROPERTIES {
            for on in [true, false] {
                let mut options = DeployOptions::default();
                (property.set)(&mut options, on);
                let (xml, _) = PublishProfile::new("p", options.clone()).to_xml();
                let back = PublishProfile::parse("p", &xml).expect("profile");
                assert_eq!(back.options, options, "{}", property.name);
            }
        }
        let options = DeployOptions {
            keep_security_objects: false,
            ..DeployOptions::default()
        };
        let (xml, _) = PublishProfile::new("p", options.clone()).to_xml();
        assert_eq!(
            PublishProfile::parse("p", &xml).expect("profile").options,
            options
        );
    }

    #[test]
    fn values_are_escaped() {
        let mut profile = PublishProfile::new("p", DeployOptions::default());
        profile.target_database = Some("A&B<C>".into());
        profile
            .options
            .variables
            .insert("Note".into(), "\"x\" & 'y'".into());
        let (xml, _) = profile.to_xml();
        let back = PublishProfile::parse("p", &xml).expect("profile");
        assert_eq!(back.target_database.as_deref(), Some("A&B<C>"));
        assert_eq!(back.options.variables["Note"], "\"x\" & 'y'");
    }

    #[test]
    fn broken_profiles_say_why() {
        for (xml, reason) in [
            ("not xml", "not valid XML"),
            ("<Other/>", "not an MSBuild"),
            (
                "<Project><PropertyGroup><BlockOnPossibleDataLoss>maybe</BlockOnPossibleDataLoss></PropertyGroup></Project>",
                "BlockOnPossibleDataLoss must be True or False",
            ),
        ] {
            let error = PublishProfile::parse("p", xml).expect_err(xml);
            assert!(
                error.message.fallback().contains(reason),
                "{}",
                error.message.fallback()
            );
        }
    }

    #[test]
    fn secret_looking_variables_are_recognised() {
        for name in [
            "Password",
            "DB_PWD",
            "ApiKey",
            "AccessToken",
            "StorageKey",
            "ClientSecret",
        ] {
            assert!(looks_secret(name), "{name}");
        }
        for name in ["Env", "Region", "DatabaseName", "Keyspace"] {
            assert!(!looks_secret(name), "{name}");
        }
    }

    #[test]
    fn the_library_saves_lists_loads_and_deletes() {
        let folder = tempfile::tempdir().expect("temp");
        let library = ProfileLibrary::at(folder.path().join("profiles"));
        assert!(library.list().is_empty());
        let mut profile = PublishProfile::new("Nightly", DeployOptions::default());
        profile.target_database = Some("Shop".into());
        library.save(&profile, false).expect("saved");
        assert_eq!(
            library.save(&profile, false).expect_err("exists").kind,
            DacpacErrorKind::OutputExists
        );
        library.save(&profile, true).expect("replaced");
        std::fs::write(library.folder().join("broken.publish.xml"), "junk").expect("write");
        let listed = library.list();
        assert_eq!(listed.len(), 2);
        assert!(listed[0].1.is_err());
        assert_eq!(
            listed[1].1.as_ref().expect("ok").target_database.as_deref(),
            Some("Shop")
        );
        assert_eq!(library.load("Nightly").expect("by name").name, "Nightly");
        let path = library.path_of("Nightly").expect("path");
        assert_eq!(
            library
                .load(&path.display().to_string())
                .expect("by path")
                .name,
            "Nightly"
        );
        library.delete("Nightly").expect("deleted");
        assert!(library.load("Nightly").is_err());
        for bad in ["", "../x", "a/b", ".hidden", "c:d"] {
            assert!(library.path_of(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_profile_applies_to_the_connection_it_names() {
        let connection = ConnectionProfile::sql_login(
            "c",
            "DB.example.com",
            "u",
            sqlly_core::SecretRef {
                provider: sqlly_core::SecretProvider::InMemory,
                key: String::new(),
            },
        );
        let mut profile = PublishProfile::new("p", DeployOptions::default());
        assert!(!profile.applies_to(&connection, None));
        profile.target_server = Some(TargetServer {
            host: "db.example.com".into(),
            port: Some(connection.port),
        });
        profile.target_database = Some("Shop".into());
        assert!(profile.applies_to(&connection, Some("shop")));
        assert!(!profile.applies_to(&connection, Some("Other")));
        profile.target_server.as_mut().expect("server").port = Some(1);
        assert!(!profile.applies_to(&connection, None));
    }
}
