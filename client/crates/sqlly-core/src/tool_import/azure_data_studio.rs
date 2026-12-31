//! Azure Data Studio and VS Code (MSSQL extension) user `settings.json`.
//!
//! Azure Data Studio keeps saved connections in `datasource.connections`
//! (each `{providerName, groupId, options: {...}}`) and folders in
//! `datasource.connectionGroups`; the VS Code MSSQL extension keeps flat
//! `mssql.connections` entries (and `mssql.connectionGroups` in newer
//! releases). Both live in the editor's settings file, which is JSONC:
//! comments and trailing commas are allowed, so they are stripped first.

use std::collections::{HashMap, HashSet};

use serde_json::Value;
use sqlly_lang::sqlmodel::DatabaseType;

use super::pgadmin::{str_field, u16_field};
use super::{
    ImportedConnection, SeenLogins, SkippedConnection, ToolFileKind, ToolImportPreview, skip_reason,
};
use crate::connection::ConnectionEnvironment;
use crate::connection_url::ParsedConnectionUrl;

pub(crate) const ADS_CONNECTIONS: &str = "datasource.connections";
pub(crate) const ADS_GROUPS: &str = "datasource.connectionGroups";
pub(crate) const VSCODE_CONNECTIONS: &str = "mssql.connections";
pub(crate) const VSCODE_GROUPS: &str = "mssql.connectionGroups";

pub(super) fn looks_like(contents: &str) -> bool {
    serde_json::from_str::<Value>(&strip_jsonc(contents))
        .ok()
        .is_some_and(|v| {
            v.get(ADS_CONNECTIONS).is_some_and(Value::is_array)
                || v.get(VSCODE_CONNECTIONS).is_some_and(Value::is_array)
        })
}

pub(super) fn parse(contents: &str) -> Result<ToolImportPreview, String> {
    let root: Value = serde_json::from_str(&strip_jsonc(contents)).map_err(|e| e.to_string())?;
    Ok(read_connections(&root))
}

/// The connections of an already parsed settings file.
pub(super) fn read_connections(root: &Value) -> ToolImportPreview {
    let mut preview = ToolImportPreview {
        kind: Some(ToolFileKind::AzureDataStudioSettingsJson),
        ..Default::default()
    };
    // The same server saved in both lists (a file written for both editors)
    // is imported once, from the Azure Data Studio entry.
    let mut seen = SeenLogins::default();

    let ads_groups = group_folders(root.get(ADS_GROUPS));
    for entry in root
        .get(ADS_CONNECTIONS)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let options = entry.get("options").unwrap_or(&Value::Null);
        let provider = str_field(entry, "providerName").unwrap_or_else(|| "MSSQL".to_string());
        let group = str_field(entry, "groupId").and_then(|id| ads_groups.get(&id).cloned());
        push(
            &mut preview,
            &mut seen,
            options,
            &provider,
            group,
            Repeat::Report,
        );
    }

    let vscode_groups = group_folders(root.get(VSCODE_GROUPS));
    for entry in root
        .get(VSCODE_CONNECTIONS)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let group = str_field(entry, "groupId").and_then(|id| vscode_groups.get(&id).cloned());
        push(
            &mut preview,
            &mut seen,
            entry,
            "MSSQL",
            group,
            Repeat::Ignore,
        );
    }
    preview
}

/// What to do with an entry whose server, database and login were already
/// read from this file.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Repeat {
    /// Two entries of the same list: say one was left out.
    Report,
    /// VS Code's copy of an Azure Data Studio entry: nothing is lost.
    Ignore,
}

/// Every Microsoft Entra sign-in either editor offers (`AzureMFA`,
/// `AzureMFAAndUser`, `ActiveDirectoryInteractive`, …). SQLLY signs in to all
/// of them through the browser.
fn is_entra(authentication_type: &str) -> bool {
    let auth = authentication_type.trim().to_ascii_lowercase();
    auth.starts_with("azuremfa") || auth.starts_with("activedirectory")
}

fn push(
    preview: &mut ToolImportPreview,
    seen: &mut SeenLogins,
    options: &Value,
    provider: &str,
    group: Option<GroupFolder>,
    repeat: Repeat,
) {
    let server_field = str_field(options, "server").or_else(|| str_field(options, "host"));
    let name = str_field(options, "connectionName")
        .or_else(|| str_field(options, "profileName"))
        .or_else(|| server_field.clone())
        .unwrap_or_else(|| "Unnamed".to_string());
    let Some(engine) = provider_engine(provider) else {
        preview.skipped.push(SkippedConnection {
            name,
            reason: skip_reason(
                "services.tool_import.skip_reasons.ads_provider_unsupported",
                format!("unsupported connection provider: {provider}"),
            )
            .with_arg("provider", provider),
        });
        return;
    };
    let Some(server_field) = server_field else {
        preview.skipped.push(SkippedConnection {
            name,
            reason: skip_reason("services.tool_import.skip_reasons.no_host", "no host"),
        });
        return;
    };
    let (server, comma_port) = split_server(&server_field, engine);
    let port = u16_field(options, "port").or(comma_port);
    // The Kusto extension saves the cluster as a bare host or a URI; keep
    // the normalized https URI the Cluster URI field expects.
    let (server, port) = if engine == DatabaseType::Kusto {
        match crate::kusto_endpoint::KustoEndpoint::parse(&server) {
            Ok(endpoint) => (endpoint.base_url, Some(443)),
            Err(_) => (server, Some(443)),
        }
    } else {
        (server, port)
    };
    let database = str_field(options, "database").or_else(|| str_field(options, "dbname"));
    let auth = str_field(options, "authenticationType").unwrap_or_default();
    let integrated = auth.eq_ignore_ascii_case("Integrated");
    let entra = !integrated && is_entra(&auth);
    // The account behind an Entra sign-in is picked in the browser, so the
    // saved display name is not a login.
    let username = if integrated || entra {
        None
    } else {
        str_field(options, "user").or_else(|| str_field(options, "email"))
    };
    let had_password = options
        .get("password")
        .and_then(Value::as_str)
        .is_some_and(|p| !p.is_empty());
    let parsed = ParsedConnectionUrl {
        engine,
        server,
        port,
        database,
        username,
        // Both editors encrypt SQL Server connections unless told not to
        // (Azure Data Studio since 1.40), and Entra tokens only travel over
        // TLS, so a missing flag means on.
        encrypt: encrypt_flag(options.get("encrypt"))
            .or((entra || engine == DatabaseType::SqlServer).then_some(true)),
        // Strict is TDS 8.0, which never starts in the clear.
        tls_direct: str_field(options, "encrypt")
            .is_some_and(|v| v.eq_ignore_ascii_case("strict"))
            .then_some(true),
        trust_server_certificate: encrypt_flag(options.get("trustServerCertificate")),
        tls_mode: str_field(options, "sslmode")
            .as_deref()
            .and_then(super::libpq_tls_mode),
        integrated_security: integrated,
        ..Default::default()
    };
    let (group, group_color) = match group {
        Some(folder) => (Some(folder.path), folder.color),
        None => (None, None),
    };
    let connection = ImportedConnection {
        name,
        parsed,
        group,
        environment: ConnectionEnvironment::Unset,
        read_only: false,
        had_password,
        has_ssh_handler: false,
        ssh_tunnel: None,
        entra,
        group_color,
    };
    if !seen.insert(&connection) {
        if repeat == Repeat::Report {
            preview.skipped.push(SkippedConnection {
                name: connection.name,
                reason: skip_reason(
                    "services.tool_import.skip_reasons.ads_listed_twice",
                    "the same server, database and login is in the list more than once",
                ),
            });
        }
        return;
    }
    if engine == DatabaseType::SqlServer {
        for reason in losses(options, &auth, entra, &connection.parsed.server) {
            preview.notes.push(SkippedConnection {
                name: connection.name.clone(),
                reason,
            });
        }
    }
    preview.connections.push(connection);
}

/// What a SQL Server entry says that a SQLLY connection cannot keep.
fn losses(options: &Value, auth: &str, entra: bool, server: &str) -> Vec<crate::DisplayMessage> {
    let mut losses = Vec::new();
    let auth = auth.trim();
    let interactive = ["azuremfa", "azuremfaanduser", "activedirectoryinteractive"]
        .contains(&auth.to_ascii_lowercase().as_str());
    if entra && !interactive {
        losses.push(
            skip_reason(
                "services.ads_profile.note.sign_in",
                format!(
                    "the connection comes over without its {auth} sign-in; SQLLY signs in through your browser instead"
                ),
            )
            .with_arg("method", auth),
        );
    }
    for (option, value) in [
        (
            "hostNameInCertificate",
            str_field(options, "hostNameInCertificate"),
        ),
        (
            "applicationIntent",
            // ReadWrite is what SQLLY does anyway.
            str_field(options, "applicationIntent")
                .filter(|intent| !intent.trim().eq_ignore_ascii_case("ReadWrite")),
        ),
    ] {
        if let Some(value) = value {
            losses.push(
                skip_reason(
                    "services.ads_profile.note.option",
                    format!(
                        "the connection comes over without {option} = {value}, which SQLLY has no setting for"
                    ),
                )
                .with_arg("option", option)
                .with_arg("value", value),
            );
        }
    }
    // With or without a port: the whole name is dialled, and never resolves.
    if let Some((_, instance)) = server.split_once('\\') {
        losses.push(
            skip_reason(
                "services.ads_profile.note.named_instance",
                format!(
                    "the connection comes over, but SQLLY doesn't look up the port of a named instance. Edit it to use the server name without \\{instance}, and the instance's own port"
                ),
            )
            .with_arg("instance", instance),
        );
    }
    losses
}

fn provider_engine(provider: &str) -> Option<DatabaseType> {
    match provider.to_ascii_uppercase().as_str() {
        "MSSQL" | "" => Some(DatabaseType::SqlServer),
        "PGSQL" | "POSTGRES" | "POSTGRESQL" => Some(DatabaseType::Postgres),
        "MYSQL" => Some(DatabaseType::MySql),
        // Azure Data Explorer (the Kusto extension). Azure Monitor Logs
        // (`LOGANALYTICS`) is a different service and stays unsupported.
        "KUSTO" => Some(DatabaseType::Kusto),
        _ => None,
    }
}

/// SQL Server tools write a non-default port as `host,port` (and accept a
/// `tcp:` prefix); a named instance stays as `host\instance`.
fn split_server(raw: &str, engine: DatabaseType) -> (String, Option<u16>) {
    let raw = raw.trim();
    let raw = raw
        .strip_prefix("tcp:")
        .or_else(|| raw.strip_prefix("TCP:"))
        .unwrap_or(raw);
    if engine == DatabaseType::SqlServer
        && let Some((host, port)) = raw.rsplit_once(',')
        && let Ok(port) = port.trim().parse::<u16>()
    {
        return (host.trim().to_string(), Some(port));
    }
    (raw.to_string(), None)
}

fn encrypt_flag(value: Option<&Value>) -> Option<bool> {
    match value? {
        Value::Bool(b) => Some(*b),
        Value::String(s) => match s.to_ascii_lowercase().as_str() {
            "true" | "mandatory" | "strict" | "yes" => Some(true),
            "false" | "optional" | "no" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// A connection group as the SQLLY project it becomes.
#[derive(Debug, Clone, PartialEq, Eq)]
struct GroupFolder {
    /// Every name from the top down (`Client A / Prod`), so two groups that
    /// share a leaf name stay apart.
    path: String,
    /// `#RRGGBB`, or `None` when the file has no usable color.
    color: Option<String>,
}

const GROUP_SEPARATOR: &str = " / ";
/// Deeper nesting than this is a damaged file, not a folder tree.
const MAX_GROUP_DEPTH: usize = 32;

/// Group id → folder. The tree's invisible `ROOT` group is no folder. A
/// parent that is missing, or that leads back to the group itself, ends the
/// path there; the group is still kept.
fn group_folders(groups: Option<&Value>) -> HashMap<String, GroupFolder> {
    struct Node {
        name: String,
        parent: Option<String>,
        color: Option<String>,
    }
    let mut nodes: HashMap<String, Node> = HashMap::new();
    for group in groups.and_then(Value::as_array).into_iter().flatten() {
        let (Some(id), Some(name)) = (str_field(group, "id"), str_field(group, "name")) else {
            continue;
        };
        let parent = str_field(group, "parentId");
        if parent.is_none() && name.eq_ignore_ascii_case("ROOT") {
            continue;
        }
        nodes.entry(id).or_insert(Node {
            name,
            parent,
            color: str_field(group, "color").and_then(|color| hex_color(&color)),
        });
    }
    nodes
        .iter()
        .map(|(id, node)| {
            let mut names = vec![node.name.as_str()];
            let mut visited = HashSet::from([id.as_str()]);
            let mut parent = node.parent.as_deref();
            while let Some(parent_id) = parent
                && names.len() < MAX_GROUP_DEPTH
                && visited.insert(parent_id)
                && let Some(node) = nodes.get(parent_id)
            {
                names.push(node.name.as_str());
                parent = node.parent.as_deref();
            }
            names.reverse();
            let folder = GroupFolder {
                path: names.join(GROUP_SEPARATOR),
                color: node.color.clone(),
            };
            (id.clone(), folder)
        })
        .collect()
}

/// `#RRGGBB` as written, or `None` for anything else.
fn hex_color(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let digits = raw.strip_prefix('#')?;
    (digits.len() == 6 && digits.bytes().all(|b| b.is_ascii_hexdigit())).then(|| raw.to_string())
}

/// Removes `//` and `/* */` comments outside strings and commas that sit
/// directly before a closing `}` or `]`, turning a JSONC settings file into
/// JSON `serde_json` accepts.
pub(crate) fn strip_jsonc(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let mut in_string = false;
    while i < chars.len() {
        let c = chars[i];
        if in_string {
            out.push(c);
            if c == '\\' && i + 1 < chars.len() {
                out.push(chars[i + 1]);
                i += 2;
                continue;
            }
            if c == '"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                out.push(c);
                i += 1;
            }
            '/' if chars.get(i + 1) == Some(&'/') => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            '/' if chars.get(i + 1) == Some(&'*') => {
                i += 2;
                while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                    i += 1;
                }
                i += 2;
            }
            ',' => {
                // Look past whitespace and comments for a closing bracket.
                let mut j = i + 1;
                loop {
                    while j < chars.len() && chars[j].is_whitespace() {
                        j += 1;
                    }
                    if chars.get(j) == Some(&'/') && chars.get(j + 1) == Some(&'/') {
                        while j < chars.len() && chars[j] != '\n' {
                            j += 1;
                        }
                        continue;
                    }
                    if chars.get(j) == Some(&'/') && chars.get(j + 1) == Some(&'*') {
                        j += 2;
                        while j < chars.len()
                            && !(chars[j] == '*' && chars.get(j + 1) == Some(&'/'))
                        {
                            j += 1;
                        }
                        j += 2;
                        continue;
                    }
                    break;
                }
                if !matches!(chars.get(j), Some('}') | Some(']')) {
                    out.push(',');
                }
                i += 1;
            }
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kusto_connections_import_as_azure_data_explorer() {
        let text = r#"{"datasource.connections":[
            {"providerName":"KUSTO","options":{"connectionName":"help","server":"help.kusto.windows.net","database":"Samples","authenticationType":"AzureMFA"}},
            {"providerName":"LOGANALYTICS","options":{"connectionName":"logs","server":"https://api.loganalytics.io/v1/workspaces/x"}}
        ]}"#;
        let preview = parse(text).unwrap();
        assert_eq!(preview.connections.len(), 1);
        let parsed = &preview.connections[0].parsed;
        assert_eq!(parsed.engine, DatabaseType::Kusto);
        assert_eq!(parsed.server, "https://help.kusto.windows.net");
        assert_eq!(parsed.port, Some(443));
        assert_eq!(parsed.database.as_deref(), Some("Samples"));
        assert_eq!(preview.skipped.len(), 1);
    }

    #[test]
    fn strict_encryption_stays_strict() {
        for (encrypt, strict) in [("Strict", true), ("Mandatory", false)] {
            let text = format!(
                r#"{{"datasource.connections":[{{"providerName":"MSSQL","options":{{"connectionName":"a","server":"sql.example","authenticationType":"SqlLogin","user":"u","encrypt":"{encrypt}"}}}}]}}"#
            );
            let preview = parse(&text).unwrap();
            let (bundle, _) =
                super::super::preview_to_bundle(&preview, &std::collections::HashSet::new());
            assert!(bundle.profiles[0].encrypt);
            assert_eq!(bundle.profiles[0].tls_direct, strict, "{encrypt}");
        }
    }

    fn folders(json: &str) -> HashMap<String, GroupFolder> {
        group_folders(Some(&serde_json::from_str(json).unwrap()))
    }

    #[test]
    fn groups_that_share_a_name_keep_their_full_path() {
        let groups = folders(
            r##"[
            {"name":"ROOT","id":"r"},
            {"name":"Client A","id":"a","parentId":"r","color":"#A1634D"},
            {"name":"Client B","id":"b","parentId":"r"},
            {"name":"Prod","id":"ap","parentId":"a","color":"#ff0000"},
            {"name":"Prod","id":"bp","parentId":"b","color":"red"}]"##,
        );
        assert!(!groups.contains_key("r"));
        assert_eq!(groups["ap"].path, "Client A / Prod");
        assert_eq!(groups["bp"].path, "Client B / Prod");
        assert_eq!(groups["ap"].color.as_deref(), Some("#ff0000"));
        assert_eq!(groups["bp"].color, None, "only #RRGGBB is a color");
    }

    #[test]
    fn group_cycles_and_missing_parents_end_the_path() {
        let groups = folders(
            r#"[
            {"name":"One","id":"1","parentId":"2"},
            {"name":"Two","id":"2","parentId":"1"},
            {"name":"Self","id":"3","parentId":"3"},
            {"name":"Orphan","id":"4","parentId":"gone"}]"#,
        );
        assert_eq!(groups["1"].path, "Two / One");
        assert_eq!(groups["2"].path, "One / Two");
        assert_eq!(groups["3"].path, "Self");
        assert_eq!(groups["4"].path, "Orphan");
    }

    #[test]
    fn hex_color_rejects_everything_but_rrggbb() {
        assert_eq!(hex_color(" #A1634D ").as_deref(), Some("#A1634D"));
        for bad in ["", "#", "#fff", "A1634D", "#A1634DFF", "#ééé", "#12345g"] {
            assert_eq!(hex_color(bad), None, "{bad}");
        }
    }

    #[test]
    fn entra_sign_ins_are_not_sql_logins() {
        for auth in [
            "AzureMFA",
            "AzureMFAAndUser",
            "azuremfa",
            "ActiveDirectoryInteractive",
            "ActiveDirectoryDefault",
        ] {
            assert!(is_entra(auth), "{auth}");
        }
        for auth in ["", "SqlLogin", "Integrated"] {
            assert!(!is_entra(auth), "{auth}");
        }
    }

    #[test]
    fn strip_jsonc_keeps_slashes_inside_strings() {
        let text =
            "{\n  // comment\n  \"url\": \"http://x/*y*/\", /* block */\n  \"a\": [1, 2,],\n}";
        let value: Value = serde_json::from_str(&strip_jsonc(text)).unwrap();
        assert_eq!(value["url"], "http://x/*y*/");
        assert_eq!(value["a"], serde_json::json!([1, 2]));
    }

    #[test]
    fn split_server_reads_comma_port_for_sql_server_only() {
        assert_eq!(
            split_server("tcp:db.example.com,14330", DatabaseType::SqlServer),
            ("db.example.com".to_string(), Some(14330))
        );
        assert_eq!(
            split_server(r"host\SQLEXPRESS", DatabaseType::SqlServer),
            (r"host\SQLEXPRESS".to_string(), None)
        );
    }
}
