//! Toad for Oracle `Connections.xml`, from
//! `%APPDATA%\Quest Software\Toad for Oracle\<version>\User Files\`.
//!
//! Quest does not publish the format, so entries are read leniently: a value
//! may be a child element or an attribute, in any letter case, and an entry
//! that names no database is reported instead of guessed at. Saved passwords
//! are encrypted by Toad; they are never decrypted or copied, only noticed
//! so the preview can say they were left behind.

use roxmltree::Node;
use sqlly_lang::sqlmodel::DatabaseType;

use super::{ImportedConnection, SkippedConnection, ToolFileKind, ToolImportPreview, skip_reason};
use crate::connection::ConnectionEnvironment;
use crate::connection_url::{ParsedConnectionUrl, parse_connection_url};
use crate::oracle_tns::{OracleConnectionOptions, OracleSessionRole};

/// Navicat's export also holds `Connection` elements under `Connections`,
/// with every value in attributes; Toad writes `User` and `Server` elements.
pub(super) fn looks_like(contents: &str) -> bool {
    let Ok(doc) = roxmltree::Document::parse(contents.trim_start_matches('\u{feff}')) else {
        return false;
    };
    let root = doc.root_element();
    root.tag_name().name().eq_ignore_ascii_case("Connections")
        && entries(root).any(|entry| {
            entry.children().any(|child| {
                child.is_element()
                    && ["User", "Server"]
                        .iter()
                        .any(|name| child.tag_name().name().eq_ignore_ascii_case(name))
            })
        })
}

pub(super) fn parse(contents: &str) -> Result<ToolImportPreview, String> {
    let doc = roxmltree::Document::parse(contents.trim_start_matches('\u{feff}'))
        .map_err(|e| e.to_string())?;
    let mut preview = ToolImportPreview {
        kind: Some(ToolFileKind::ToadConnectionsXml),
        ..Default::default()
    };
    let mut not_carried = std::collections::BTreeSet::new();
    for entry in entries(doc.root_element()) {
        match convert(entry) {
            Ok(connection) => {
                preview.connections.push(connection);
                not_carried.extend(left_behind(entry));
            }
            Err(skipped) => preview.skipped.push(skipped),
        }
    }
    preview.not_carried = not_carried.into_iter().collect();
    Ok(preview)
}

/// Settings of `entry` that are filled in and that [`convert`] does not read.
/// Saved passwords have a note of their own.
fn left_behind<'a>(entry: Node<'a, '_>) -> impl Iterator<Item = String> + 'a {
    const READ: [&str; 13] = [
        "type",
        "User",
        "Password",
        "Server",
        "Alias",
        "Name",
        "Host",
        "Port",
        "ServiceName",
        "Sid",
        "ConnectionType",
        "ConnectionMode",
        "ConnectAs",
    ];
    let names = entry
        .children()
        .filter(|child| child.is_element())
        .map(|child| child.tag_name().name().to_string())
        .chain(entry.attributes().map(|a| a.name().to_string()));
    names.filter(move |name| {
        !READ.iter().any(|read| read.eq_ignore_ascii_case(name))
            && value(entry, name).is_some_and(|text| !text.eq_ignore_ascii_case("false"))
    })
}

fn entries<'a, 'i>(root: Node<'a, 'i>) -> impl Iterator<Item = Node<'a, 'i>> {
    root.descendants().filter(|node| {
        node.is_element() && node.tag_name().name().eq_ignore_ascii_case("Connection")
    })
}

/// A value of the entry: child element first, then attribute.
fn value(entry: Node<'_, '_>, name: &str) -> Option<String> {
    let element = entry
        .children()
        .find(|c| c.is_element() && c.tag_name().name().eq_ignore_ascii_case(name))
        .map(|c| {
            c.descendants()
                .filter_map(|n| n.is_text().then(|| n.text()).flatten())
                .collect()
        });
    let text: String = element.or_else(|| {
        entry
            .attributes()
            .find(|a| a.name().eq_ignore_ascii_case(name))
            .map(|a| a.value().to_string())
    })?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

fn convert(entry: Node<'_, '_>) -> Result<ImportedConnection, SkippedConnection> {
    let user = value(entry, "User");
    let server = value(entry, "Server");
    let alias = value(entry, "Alias");
    let target_name = server.clone().or_else(|| value(entry, "Host"));
    let name =
        alias
            .or_else(|| value(entry, "Name"))
            .unwrap_or_else(|| match (&user, &target_name) {
                (Some(user), Some(target)) => format!("{user}@{target}"),
                (None, Some(target)) => target.clone(),
                (Some(user), None) => user.clone(),
                (None, None) => "Unnamed".to_string(),
            });
    let skip = |reason| SkippedConnection {
        name: name.clone(),
        reason,
    };
    let unsupported = |kind: String| {
        skip_reason(
            "services.tool_import.skip_reasons.connection_type_unsupported",
            format!("{kind} is not supported"),
        )
        .with_arg("connection_type", kind)
    };
    if let Some(kind) = value(entry, "type").filter(|kind| !kind.eq_ignore_ascii_case("Oracle")) {
        return Err(skip(unsupported(kind)));
    }
    // An LDAP name cannot be looked up in a tnsnames.ora.
    if let Some(kind) = value(entry, "ConnectionType").filter(|k| k.eq_ignore_ascii_case("LDAP")) {
        return Err(skip(unsupported(kind)));
    }

    let port = match value(entry, "Port") {
        None => None,
        Some(text) => match text.parse::<u16>() {
            Ok(port) if port > 0 => Some(port),
            _ => {
                return Err(skip(
                    skip_reason(
                        "services.tool_import.skip_reasons.url_invalid_port",
                        format!("the connection URL has an invalid port: {text}"),
                    )
                    .with_arg("port", text),
                ));
            }
        },
    };
    // Signing in with another role than the saved one would be a surprise.
    let role = match value(entry, "ConnectionMode").or_else(|| value(entry, "ConnectAs")) {
        None => OracleSessionRole::default(),
        Some(mode) => match OracleSessionRole::parse(&mode) {
            Some(role) => role,
            None => return Err(skip(unsupported(mode))),
        },
    };

    let mut parsed = match value(entry, "Host") {
        Some(host) => ParsedConnectionUrl {
            engine: DatabaseType::Oracle,
            server: host,
            port,
            database: value(entry, "ServiceName")
                .or_else(|| value(entry, "Sid").map(|sid| format!("SID:{sid}"))),
            ..Default::default()
        },
        None => match server {
            Some(server) => target(&server).map_err(skip)?,
            None => {
                return Err(skip(skip_reason(
                    "services.tool_import.skip_reasons.no_host",
                    "no host",
                )));
            }
        },
    };
    parsed.username = user;
    // `Server` may never carry credentials, but if one did it is dropped.
    let embedded_password = parsed.password.take().is_some();
    if role != OracleSessionRole::default() {
        parsed.oracle_options = Some(OracleConnectionOptions {
            session_role: role,
            ..parsed.oracle_options.take().unwrap_or_default()
        });
    }

    let mut folders: Vec<String> = entry
        .ancestors()
        .skip(1)
        .filter(|node| {
            let tag = node.tag_name().name();
            node.is_element()
                && (tag.eq_ignore_ascii_case("Folder") || tag.eq_ignore_ascii_case("Group"))
        })
        .filter_map(|folder| value(folder, "Name"))
        .collect();
    folders.reverse();

    Ok(ImportedConnection {
        name,
        parsed,
        group: (!folders.is_empty()).then(|| folders.join("/")),
        environment: ConnectionEnvironment::default(),
        read_only: false,
        had_password: embedded_password || value(entry, "Password").is_some(),
        has_ssh_handler: false,
        entra: false,
        group_color: None,
        ssh_tunnel: None,
    })
}

/// Toad's `Server`: `host:port/service`, `host:port:sid`, a full descriptor
/// or a `tnsnames.ora` alias.
fn target(server: &str) -> Result<ParsedConnectionUrl, crate::DisplayMessage> {
    let easy_connect =
        server.contains('/') && !server.starts_with(['/', '(']) && !server.contains("://");
    let prefix = if easy_connect { "//" } else { "" };
    parse_connection_url(&format!("jdbc:oracle:thin:@{prefix}{server}"))
        .map_err(|error| super::dbeaver_url_skip_reason(&error))
}
