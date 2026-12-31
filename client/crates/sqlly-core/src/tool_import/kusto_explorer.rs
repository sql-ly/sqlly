//! Kusto.Explorer `UserConnections.xml`.
//!
//! Kusto.Explorer (Microsoft's Windows desktop KQL tool) keeps its
//! connection panel in `%LOCALAPPDATA%\Kusto.Explorer\UserConnections.xml`
//! (older ClickOnce builds: `%APPDATA%\Kusto.Explorer\`). The file is .NET
//! serializer XML: an `ArrayOfServerDescriptionBase` root holding
//! `ServerDescriptionBase` entries with `Name`, `Details` and a Kusto
//! `ConnectionString`; a connection group is an entry with a `Name` and
//! nested entries instead of a connection string, and groups nest.
//!
//! Entries are recognized by shape, not by element names or namespaces:
//! any element with a `ConnectionString` child is a connection, any other
//! element with a `Name` child that contains connections is a folder.
//! Application keys, passwords and user tokens in a connection string are
//! never read into the import; every imported cluster signs in with
//! Microsoft Entra.

use std::collections::HashSet;

use roxmltree::Node;
use sqlly_lang::sqlmodel::DatabaseType;

use super::{ImportedConnection, SkippedConnection, ToolFileKind, ToolImportPreview, skip_reason};
use crate::connection::ConnectionEnvironment;
use crate::connection_url::ParsedConnectionUrl;
use crate::kusto_endpoint::{KustoConnectionString, KustoEndpoint, KustoEndpointError};

/// Deepest folder nesting read. Kusto.Explorer's own groups nest a few
/// levels; a file nested deeper than this is not one it wrote, and its
/// deeper entries are skipped rather than followed.
const MAX_DEPTH: usize = 64;

/// Connection-string keys whose values are secrets: never imported.
const SECRET_KEYS: &[&str] = &[
    "application key",
    "applicationkey",
    "appkey",
    "password",
    "pwd",
    "user token",
    "usertoken",
    "usrtoken",
    "application token",
    "applicationtoken",
    "apptoken",
    "application client secret",
];

/// Whether an XML file holds Kusto.Explorer connections.
pub fn looks_like(contents: &str) -> bool {
    contents.contains("ArrayOfServerDescriptionBase")
        || (contents.contains("ServerDescriptionBase") && contents.contains("ConnectionString"))
}

pub fn parse(contents: &str) -> Result<ToolImportPreview, String> {
    let text = contents.trim_start_matches('\u{feff}');
    let doc = roxmltree::Document::parse(text).map_err(|e| e.to_string())?;
    let mut preview = ToolImportPreview {
        kind: Some(ToolFileKind::KustoExplorerUserConnectionsXml),
        ..Default::default()
    };
    let mut seen = HashSet::new();
    collect(doc.root_element(), &mut seen, &mut preview);
    Ok(preview)
}

/// [`parse`] for one of several group files: entries the file puts in no
/// group of its own go in a group named after the file. The main
/// `User*.xml` files are not groups.
pub fn parse_group_file(stem: &str, contents: &str) -> Result<ToolImportPreview, String> {
    let mut preview = parse(contents)?;
    let stem = stem.trim();
    if !stem.is_empty() && !stem.to_ascii_lowercase().starts_with("user") {
        for connection in &mut preview.connections {
            connection.group.get_or_insert_with(|| stem.to_string());
        }
    }
    Ok(preview)
}

/// The cluster address and database a script selects with Kusto.Explorer's
/// `#connect cluster('help').database('Samples')` line, read from the lines
/// before the first query text. The address is only a hint to match a saved
/// connection; nothing connects to it.
pub fn connect_directive(script: &str) -> Option<(String, Option<String>)> {
    let line = script
        .trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .take_while(|line| line.is_empty() || line.starts_with("//") || line.starts_with('#'))
        .find(|line| {
            line.get(..8)
                .is_some_and(|word| word.eq_ignore_ascii_case("#connect"))
        })?;
    let argument = |name: &str| {
        let at = line.to_ascii_lowercase().find(&format!("{name}("))?;
        let rest = line.get(at + name.len() + 1..)?.trim_start();
        let quote = rest.chars().next().filter(|c| matches!(c, '\'' | '"'))?;
        let value = rest[1..].split(quote).next()?.trim();
        (!value.is_empty()).then(|| value.to_string())
    };
    let cluster = argument("cluster")?;
    // A bare name is a cluster in the public cloud, as in KQL's cluster().
    let address = if cluster.contains('.') || cluster.contains("://") {
        cluster
    } else {
        format!("{cluster}.kusto.windows.net")
    };
    let endpoint = KustoEndpoint::parse(&address).ok()?;
    Some((endpoint.base_url, argument("database")))
}

/// Decodes the file's bytes: UTF-8 (with or without BOM) or UTF-16 with a
/// BOM, which .NET writers produce when asked for `Encoding.Unicode`.
pub fn decode(bytes: &[u8]) -> Result<String, String> {
    let utf16 = |be: bool| {
        let (pairs, _) = bytes[2..].as_chunks::<2>();
        let units: Vec<u16> = pairs
            .iter()
            .map(|&pair| {
                if be {
                    u16::from_be_bytes(pair)
                } else {
                    u16::from_le_bytes(pair)
                }
            })
            .collect();
        String::from_utf16(&units).map_err(|e| e.to_string())
    };
    match bytes {
        [0xFF, 0xFE, ..] => utf16(false),
        [0xFE, 0xFF, ..] => utf16(true),
        _ => std::str::from_utf8(bytes)
            .map(str::to_string)
            .map_err(|e| e.to_string()),
    }
}

/// One pass over the document, in document order, with no recursion: every
/// element with a `ConnectionString` child is an entry, and its folder path
/// is the `Name` of each ancestor between it and the root. An entry nested
/// deeper than [`MAX_DEPTH`] is skipped.
fn collect(root: Node<'_, '_>, seen: &mut HashSet<String>, preview: &mut ToolImportPreview) {
    for entry in root.descendants().filter(Node::is_element) {
        if entry == root || child_element(entry, "ConnectionString").is_none() {
            continue;
        }
        let folders = match placement(entry, root) {
            Placement::Folders(folders) => folders,
            // Kusto.Explorer nests only groups; whatever sits inside a
            // connection is not an entry of its own.
            Placement::InsideConnection => continue,
            Placement::TooDeep => {
                preview.skipped.push(SkippedConnection {
                    name: child_text(entry, "Name").unwrap_or_else(|| "Unnamed".to_string()),
                    reason: too_deep(),
                });
                continue;
            }
        };
        match child_text(entry, "ConnectionString") {
            Some(connection_string) => push(entry, &connection_string, &folders, seen, preview),
            // An entry with an empty connection string: nothing to reach.
            None => preview.skipped.push(SkippedConnection {
                name: child_text(entry, "Name").unwrap_or_else(|| "Unnamed".to_string()),
                reason: missing_cluster(),
            }),
        }
    }
}

/// Where an entry sits in the file.
enum Placement {
    /// The folder names above it, outermost first.
    Folders(Vec<String>),
    /// Under another connection entry.
    InsideConnection,
    /// More than [`MAX_DEPTH`] elements below the root.
    TooDeep,
}

/// Walks at most [`MAX_DEPTH`] ancestors, so the cost per entry is bounded
/// however deep the file nests.
fn placement(entry: Node<'_, '_>, root: Node<'_, '_>) -> Placement {
    let mut folders = Vec::new();
    for (depth, ancestor) in entry.ancestors().skip(1).enumerate() {
        if ancestor == root || !ancestor.is_element() {
            break;
        }
        if depth >= MAX_DEPTH {
            return Placement::TooDeep;
        }
        if child_element(ancestor, "ConnectionString").is_some() {
            return Placement::InsideConnection;
        }
        if let Some(name) = child_text(ancestor, "Name") {
            folders.push(name);
        }
    }
    folders.reverse();
    Placement::Folders(folders)
}

fn push(
    entry: Node<'_, '_>,
    connection_string: &str,
    folders: &[String],
    seen: &mut HashSet<String>,
    preview: &mut ToolImportPreview,
) {
    let parsed = KustoConnectionString::parse(connection_string).unwrap_or_default();
    let pairs = &parsed.pairs;
    // A bare cluster URI (no `key=value`) is accepted as the data source.
    let source = parsed.data_source().map(str::to_string).or_else(|| {
        let text = connection_string.trim();
        (parsed.pairs.is_empty() && !text.is_empty()).then(|| text.to_string())
    });
    let name = child_text(entry, "Name")
        .or_else(|| source.clone())
        .unwrap_or_else(|| "Unnamed".to_string());
    let Some(source) = source else {
        preview.skipped.push(SkippedConnection {
            name,
            reason: missing_cluster(),
        });
        return;
    };
    let endpoint = match KustoEndpoint::parse(&source) {
        Ok(endpoint) if endpoint.local || endpoint.accepts_token() => endpoint,
        Err(KustoEndpointError::Empty) => {
            preview.skipped.push(SkippedConnection {
                name,
                reason: missing_cluster(),
            });
            return;
        }
        _ => {
            preview.skipped.push(invalid_cluster(name, &source));
            return;
        }
    };
    let database = parsed
        .database()
        .map(str::to_string)
        .or(endpoint.database_from_path)
        .filter(|db| !db.is_empty());
    let had_secret = pairs
        .iter()
        .any(|(key, value)| SECRET_KEYS.contains(&key.as_str()) && !value.trim().is_empty());
    let key = format!(
        "{}|{}",
        endpoint.base_url.to_ascii_lowercase(),
        database.as_deref().unwrap_or("").to_ascii_lowercase()
    );
    if !seen.insert(key) {
        return;
    }
    let group = (!folders.is_empty()).then(|| folders.join("/"));
    preview.connections.push(ImportedConnection {
        name,
        parsed: ParsedConnectionUrl {
            engine: DatabaseType::Kusto,
            server: endpoint.base_url,
            port: Some(443),
            database,
            ..Default::default()
        },
        group,
        environment: ConnectionEnvironment::Unset,
        read_only: false,
        had_password: had_secret,
        has_ssh_handler: false,
        ssh_tunnel: None,
        entra: false,
        group_color: None,
    });
}

fn missing_cluster() -> crate::DisplayMessage {
    skip_reason(
        "services.tool_import.skip_reasons.kusto_cluster_missing",
        "the connection string names no cluster (Data Source)",
    )
}

fn too_deep() -> crate::DisplayMessage {
    skip_reason(
        "services.tool_import.skip_reasons.kusto_nested_too_deep",
        "the entry is nested deeper than SQLLY reads",
    )
}

fn invalid_cluster(name: String, source: &str) -> SkippedConnection {
    SkippedConnection {
        name,
        reason: skip_reason(
            "services.tool_import.skip_reasons.kusto_cluster_invalid",
            format!("{source} is not an Azure Data Explorer or Fabric KQL cluster address"),
        )
        .with_arg("cluster", source),
    }
}

/// The first child element with this local name (any namespace).
fn child_element<'a, 'input>(node: Node<'a, 'input>, name: &str) -> Option<Node<'a, 'input>> {
    node.children()
        .find(|n| n.is_element() && n.tag_name().name() == name)
}

/// The trimmed, non-empty text of the first child element named `name`.
fn child_text(node: Node<'_, '_>, name: &str) -> Option<String> {
    let element = child_element(node, name)?;
    let text: String = element
        .descendants()
        .filter(Node::is_text)
        .filter_map(|n| n.text())
        .collect();
    Some(text.trim().to_string()).filter(|t| !t.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<ArrayOfServerDescriptionBase xmlns:i="http://www.w3.org/2001/XMLSchema-instance" xmlns="http://schemas.datacontract.org/2004/07/Kusto.Explorer">
  <ServerDescriptionBase i:type="ServerDescription">
    <Name>Help</Name>
    <ConnectionString>Data Source=https://help.kusto.windows.net:443;Initial Catalog=Samples;AAD Federated Security=True</ConnectionString>
  </ServerDescriptionBase>
  <ServerDescriptionBase i:type="ServerGroupDescription">
    <Name>Team</Name>
    <ServerDescriptions>
      <ServerDescriptionBase i:type="ServerDescription">
        <Name>App</Name>
        <ConnectionString>Addr=contoso.westus.kusto.windows.net;Database=Logs;AppClientId=00000000-0000-0000-0000-000000000000;AppKey=not-a-real-secret</ConnectionString>
      </ServerDescriptionBase>
    </ServerDescriptions>
  </ServerDescriptionBase>
  <ServerDescriptionBase i:type="ServerDescription">
    <Name>Phish</Name>
    <ConnectionString>Data Source=https://kusto.example.com;Fed=True</ConnectionString>
  </ServerDescriptionBase>
</ArrayOfServerDescriptionBase>"#;

    #[test]
    fn maps_clusters_folders_and_skips_untrusted_hosts() {
        let preview = parse(FILE).unwrap();
        assert_eq!(preview.connections.len(), 2);
        let help = &preview.connections[0];
        assert_eq!(help.parsed.engine, DatabaseType::Kusto);
        assert_eq!(help.parsed.server, "https://help.kusto.windows.net");
        assert_eq!(help.parsed.database.as_deref(), Some("Samples"));
        assert!(!help.had_password);
        let app = &preview.connections[1];
        assert_eq!(
            app.parsed.server,
            "https://contoso.westus.kusto.windows.net"
        );
        assert_eq!(app.group.as_deref(), Some("Team"));
        assert!(app.had_password);
        assert_eq!(preview.skipped.len(), 1);
        assert_eq!(preview.skipped[0].name, "Phish");
        assert_eq!(
            preview.skipped[0].reason.key(),
            Some("services.tool_import.skip_reasons.kusto_cluster_invalid")
        );
    }

    // Regression: the walk recursed once per nesting level and rescanned
    // each subtree, so a deeply nested file hung the import and then
    // overflowed the stack. It is one bounded pass now.
    #[test]
    fn a_deeply_nested_file_is_read_without_recursion() {
        let depth = 20_000;
        let mut file = String::from("<Root>");
        for _ in 0..depth {
            file.push_str("<G>");
        }
        file.push_str(
            "<E><Name>Deep</Name><ConnectionString>Data Source=help.kusto.windows.net</ConnectionString></E>",
        );
        for _ in 0..depth {
            file.push_str("</G>");
        }
        file.push_str(
            "<E><Name>Top</Name><ConnectionString>Cluster=\"help.kusto.windows.net\";db=Samples</ConnectionString></E></Root>",
        );
        // roxmltree may itself refuse nesting this deep; either way the
        // import returns instead of hanging or crashing.
        let Ok(preview) = parse(&file) else { return };
        assert_eq!(preview.connections.len(), 1);
        assert_eq!(preview.connections[0].name, "Top");
        assert_eq!(
            preview.connections[0].parsed.database.as_deref(),
            Some("Samples")
        );
        assert_eq!(preview.skipped.len(), 1);
        assert_eq!(
            preview.skipped[0].reason.key(),
            Some("services.tool_import.skip_reasons.kusto_nested_too_deep")
        );
    }

    #[test]
    fn nested_groups_keep_their_folder_path() {
        let file = r#"<Root><G><Name>A</Name><L><G><Name>B</Name><L>
            <E><Name>C</Name><ConnectionString>Data Source=help.kusto.windows.net</ConnectionString>
               <Inner><ConnectionString>Data Source=other.kusto.windows.net</ConnectionString></Inner></E>
            <E><Name>Empty</Name><ConnectionString></ConnectionString></E>
            </L></G></L></G></Root>"#;
        let preview = parse(file).unwrap();
        assert_eq!(preview.connections.len(), 1);
        assert_eq!(preview.connections[0].group.as_deref(), Some("A/B"));
        assert_eq!(preview.skipped.len(), 1);
        assert_eq!(preview.skipped[0].name, "Empty");
    }

    #[test]
    fn a_group_file_names_the_group() {
        let file = r#"<ArrayOfServerDescriptionBase>
            <E><Name>A</Name><ConnectionString>Data Source=a.kusto.windows.net</ConnectionString></E>
            <G><Name>Inner</Name><E><Name>B</Name><ConnectionString>Data Source=b.kusto.windows.net</ConnectionString></E></G>
            </ArrayOfServerDescriptionBase>"#;
        let groups = |stem| -> Vec<Option<String>> {
            let preview = parse_group_file(stem, file).unwrap();
            preview.connections.into_iter().map(|c| c.group).collect()
        };
        assert_eq!(
            groups("Ops team"),
            [Some("Ops team".to_string()), Some("Inner".to_string())]
        );
        assert_eq!(groups("UserConnections"), [None, Some("Inner".to_string())]);
    }

    #[test]
    fn reads_the_connect_line_of_a_script() {
        let read = |text: &str| connect_directive(text);
        assert_eq!(
            read("// hourly\r\n#connect cluster('help').database('Sam ples')\r\nT | count"),
            Some((
                "https://help.kusto.windows.net".to_string(),
                Some("Sam ples".to_string())
            ))
        );
        assert_eq!(
            read("#connect cluster(\"https://c.westus.kusto.windows.net\")"),
            Some(("https://c.westus.kusto.windows.net".to_string(), None))
        );
        assert_eq!(read("T | count\n#connect cluster('help')"), None);
        assert_eq!(read("#connect"), None);
        assert_eq!(read("#é"), None);
    }

    #[test]
    fn decodes_utf16_with_bom() {
        let mut bytes = vec![0xFF, 0xFE];
        for unit in "<a/>".encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        assert_eq!(decode(&bytes).unwrap(), "<a/>");
        assert_eq!(decode(b"<a/>").unwrap(), "<a/>");
    }
}
