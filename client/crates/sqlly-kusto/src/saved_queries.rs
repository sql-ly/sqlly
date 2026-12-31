//! Saved KQL: the header of a query kept in the SQL Library, and Azure
//! Monitor query packs read and written through Azure Resource Manager.

use serde::Serialize;
use serde_json::{Map, Value};

/// Starts the first line of a library file that carries details. The SQL
/// Library reads `connection` and `database` from the same line and skips
/// keys it does not know.
pub const HEADER_PREFIX: &str = "// sqlly:";
/// Extensions the library treats as KQL.
pub const KQL_EXTENSIONS: [&str; 2] = ["kql", "csl"];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SavedQuery {
    pub connection: Option<String>,
    pub database: Option<String>,
    pub description: Option<String>,
    pub tags: Vec<String>,
    /// The query without the header line.
    pub text: String,
}

/// One header value. It has to survive as a single quoted word on one line.
fn header_value(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('"', "'")
}

/// Tags as typed: split at commas, trimmed, without repeats.
pub fn parse_tags(text: &str) -> Vec<String> {
    let mut tags: Vec<String> = Vec::new();
    for tag in text.split(',').map(header_value) {
        if !tag.is_empty() && !tags.iter().any(|t| t.eq_ignore_ascii_case(&tag)) {
            tags.push(tag);
        }
    }
    tags
}

impl SavedQuery {
    pub fn parse(text: &str) -> Self {
        let text = text.trim_start_matches('\u{feff}');
        let (first, rest) = text.split_once('\n').unwrap_or((text, ""));
        let Some(header) = first.trim().strip_prefix(HEADER_PREFIX) else {
            return Self {
                text: text.to_string(),
                ..Self::default()
            };
        };
        let mut query = Self {
            text: rest.to_string(),
            ..Self::default()
        };
        let mut rest = header.trim();
        while let Some((key, after)) = rest.split_once('=') {
            let after = after.trim_start();
            let (value, tail) = match after.strip_prefix('"') {
                Some(quoted) => quoted.split_once('"').unwrap_or((quoted, "")),
                None => after.split_once(char::is_whitespace).unwrap_or((after, "")),
            };
            rest = tail.trim_start();
            let value = Some(value.to_string()).filter(|v| !v.is_empty());
            match key.trim() {
                "connection" => query.connection = value,
                "database" => query.database = value,
                "description" => query.description = value,
                "tags" => query.tags = parse_tags(&value.unwrap_or_default()),
                _ => {}
            }
        }
        query
    }

    pub fn render(&self) -> String {
        let mut header = String::new();
        let tags = self.tags.join(", ");
        for (key, value) in [
            ("connection", self.connection.as_deref()),
            ("database", self.database.as_deref()),
            ("tags", Some(tags.as_str())),
            ("description", self.description.as_deref()),
        ] {
            let value = header_value(value.unwrap_or_default());
            if !value.is_empty() {
                header.push_str(&format!(" {key}=\"{value}\""));
            }
        }
        let mut out = String::new();
        if !header.is_empty() {
            out = format!("{HEADER_PREFIX}{header}\n");
        }
        out.push_str(&self.text);
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out
    }

    /// Every word of `needle` occurs in the name, folder, details or text.
    pub fn matches(&self, name: &str, folder: &str, needle: &str) -> bool {
        let haystack = [
            name,
            folder,
            self.description.as_deref().unwrap_or_default(),
            &self.tags.join(" "),
            &self.text,
        ]
        .join("\n")
        .to_lowercase();
        needle
            .to_lowercase()
            .split_whitespace()
            .all(|word| haystack.contains(word))
    }
}

/// A folder path typed by the user or read from a file, as safe path parts
/// below the library. Parts that would leave it, or that Windows cannot
/// store, are rewritten or dropped.
pub fn folder_parts(folder: &str) -> Vec<String> {
    folder
        .split(['/', '\\'])
        .map(file_stem)
        .filter(|part| !part.is_empty())
        .collect()
}

/// `name` as a file or folder name on every platform, or blank when nothing
/// usable is left.
pub fn file_stem(name: &str) -> String {
    const RESERVED: [&str; 4] = ["con", "prn", "aux", "nul"];
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => ' ',
            c if c.is_control() => ' ',
            c => c,
        })
        .take(100)
        .collect();
    let cleaned = cleaned
        .trim_matches(|c: char| c == '.' || c.is_whitespace())
        .to_string();
    let base = cleaned
        .split('.')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let numbered = (base.starts_with("com") || base.starts_with("lpt"))
        && base.len() == 4
        && base.ends_with(|c: char| c.is_ascii_digit());
    if RESERVED.contains(&base.as_str()) || numbered {
        return format!("_{cleaned}");
    }
    cleaned
}

// ---- Azure Monitor query packs -------------------------------------------

pub const ARM_BASE: &str = "https://management.azure.com";
pub const QUERY_PACK_API_VERSION: &str = "2025-02-01";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueryPack {
    /// The Azure resource id, checked to be a query pack's.
    pub id: String,
    pub name: String,
    pub resource_group: String,
    pub location: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PackQuery {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub body: String,
    /// `name: value` for each label.
    pub tags: Vec<String>,
    pub modified: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PackError {
    #[error("the answer from Azure could not be read: {0}")]
    Unreadable(String),
}

fn valid_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment.len() <= 260
        && segment
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '(' | ')' | ' '))
        && !segment.trim_matches('.').is_empty()
}

/// The resource group and pack name of a query pack id. `None` for any other
/// resource, so an odd id can never send a request elsewhere in Azure.
fn pack_segments(id: &str) -> Option<(&str, &str)> {
    let parts: Vec<&str> = id.strip_prefix('/')?.split('/').collect();
    let [
        subscriptions,
        subscription,
        groups,
        group,
        providers,
        provider,
        kind,
        name,
    ] = parts[..]
    else {
        return None;
    };
    (subscriptions.eq_ignore_ascii_case("subscriptions")
        && groups.eq_ignore_ascii_case("resourceGroups")
        && providers.eq_ignore_ascii_case("providers")
        && provider.eq_ignore_ascii_case("Microsoft.OperationalInsights")
        && kind.eq_ignore_ascii_case("queryPacks")
        && [subscription, group, name].into_iter().all(valid_segment))
    .then_some((group, name))
}

/// The packs of one subscription. `None` for an id that is not one.
pub fn packs_url(subscription_id: &str) -> Option<String> {
    valid_segment(subscription_id).then(|| {
        arm_url(&format!(
            "/subscriptions/{subscription_id}/providers/Microsoft.OperationalInsights/queryPacks"
        ))
    })
}

fn arm_url(path: &str) -> String {
    format!(
        "{ARM_BASE}{}?api-version={QUERY_PACK_API_VERSION}",
        path.replace(' ', "%20")
    )
}

impl QueryPack {
    pub fn queries_url(&self) -> Option<String> {
        pack_segments(&self.id)?;
        Some(format!(
            "{}&includeBody=true",
            arm_url(&format!("{}/queries", self.id))
        ))
    }

    /// Where a query with this id is created or replaced.
    pub fn query_url(&self, query_id: &str) -> Option<String> {
        pack_segments(&self.id)?;
        valid_segment(query_id).then(|| arm_url(&format!("{}/queries/{query_id}", self.id)))
    }
}

/// The next page's address, only when it is on Azure Resource Manager: the
/// next request carries the user's token.
pub fn next_link(body: &str) -> Option<String> {
    let value: Value = serde_json::from_str(body).ok()?;
    let link = value.get("nextLink")?.as_str()?;
    let url = url::Url::parse(link).ok()?;
    (url.scheme() == "https"
        && url.host_str() == Some("management.azure.com")
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none())
    .then(|| url.to_string())
}

fn items(body: &str) -> Result<Vec<Value>, PackError> {
    let value: Value =
        serde_json::from_str(body).map_err(|e| PackError::Unreadable(e.to_string()))?;
    match value.get("value") {
        Some(Value::Array(items)) => Ok(items.clone()),
        _ => Err(PackError::Unreadable("no list in it".to_string())),
    }
}

fn string_at(value: &Value, path: &str) -> Option<String> {
    let text = value.pointer(path)?.as_str()?.trim();
    (!text.is_empty()).then(|| text.to_string())
}

pub fn read_packs(body: &str) -> Result<Vec<QueryPack>, PackError> {
    Ok(items(body)?
        .iter()
        .filter_map(|item| {
            let id = string_at(item, "/id")?;
            let (group, name) = pack_segments(&id)?;
            Some(QueryPack {
                name: string_at(item, "/name").unwrap_or_else(|| name.to_string()),
                resource_group: group.to_string(),
                location: string_at(item, "/location"),
                id,
            })
        })
        .collect())
}

/// The queries of one page, and how many had no text to show.
pub fn read_pack_queries(body: &str) -> Result<(Vec<PackQuery>, usize), PackError> {
    let items = items(body)?;
    let queries: Vec<PackQuery> = items
        .iter()
        .filter_map(|item| {
            let text = item.pointer("/properties/body")?.as_str()?;
            let id = string_at(item, "/name").or_else(|| string_at(item, "/properties/id"))?;
            let mut tags = Vec::new();
            if let Some(Value::Object(labels)) = item.pointer("/properties/tags") {
                for (label, values) in labels {
                    let values = values.as_array().map(Vec::as_slice).unwrap_or_default();
                    tags.extend(
                        values
                            .iter()
                            .filter_map(Value::as_str)
                            .map(|value| format!("{label}: {value}")),
                    );
                }
            }
            Some(PackQuery {
                name: string_at(item, "/properties/displayName").unwrap_or_else(|| id.clone()),
                description: string_at(item, "/properties/description"),
                body: text.to_string(),
                tags,
                modified: string_at(item, "/properties/timeModified"),
                id,
            })
        })
        .collect();
    let unread = items.len() - queries.len();
    Ok((queries, unread))
}

/// The body that saves a new query. A tag `name: value` becomes that label;
/// a tag without a name goes under `label`.
pub fn pack_query_body(name: &str, description: &str, text: &str, tags: &[String]) -> String {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Properties<'a> {
        display_name: &'a str,
        #[serde(skip_serializing_if = "str::is_empty")]
        description: &'a str,
        body: &'a str,
        #[serde(skip_serializing_if = "Map::is_empty")]
        tags: Map<String, Value>,
    }
    let mut labels = Map::new();
    for tag in tags {
        let (label, value) = tag
            .split_once(':')
            .map(|(label, value)| (label.trim(), value.trim()))
            .filter(|(label, value)| !label.is_empty() && !value.is_empty())
            .unwrap_or(("label", tag.trim()));
        if let Value::Array(values) = labels
            .entry(label)
            .or_insert_with(|| Value::Array(Vec::new()))
        {
            values.push(Value::String(value.to_string()));
        }
    }
    let properties = Properties {
        display_name: name.trim(),
        description: description.trim(),
        body: text,
        tags: labels,
    };
    serde_json::json!({ "properties": properties }).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_query_reads_back_as_written() {
        let query = SavedQuery {
            connection: Some("Prod \"EU\"".to_string()),
            database: Some("Logs".to_string()),
            description: Some("Errors per hour\nfor on-call = mornings".to_string()),
            tags: parse_tags("errors, on call,Errors, "),
            text: "Logs\n| where Level == \"Error\"\n".to_string(),
        };
        let file = query.render();
        assert!(file.starts_with("// sqlly: connection=\"Prod 'EU'\" database=\"Logs\""));
        let read = SavedQuery::parse(&file.replace('\n', "\r\n"));
        assert_eq!(read.text.replace("\r\n", "\n"), query.text);
        assert_eq!(read.tags, ["errors", "on call"]);
        assert_eq!(read.connection.as_deref(), Some("Prod 'EU'"));
        assert_eq!(
            read.description.as_deref(),
            Some("Errors per hour for on-call = mornings")
        );
        // A plain file is all query, its own comments included.
        let plain = "// a note\nLogs | count";
        assert_eq!(SavedQuery::parse(plain).text, plain);
        assert!(read.matches("Hourly", "ops", "ON-CALL ops hourly"));
        assert!(!read.matches("Hourly", "ops", "hourly missing"));
    }

    #[test]
    fn a_folder_cannot_leave_the_library() {
        assert_eq!(folder_parts("../../etc/cron"), ["etc", "cron"]);
        assert_eq!(folder_parts("C:\\Windows\\ops"), ["C", "Windows", "ops"]);
        assert_eq!(folder_parts(" / . / "), Vec::<String>::new());
        assert_eq!(file_stem("nul"), "_nul");
        assert_eq!(file_stem("com1.txt"), "_com1.txt");
        assert_eq!(file_stem("a/b: c?"), "a b  c");
        assert_eq!(file_stem("común"), "común");
    }

    const PACK: &str = "/subscriptions/86dc51d3/resourceGroups/my group/providers/microsoft.operationalinsights/queryPacks/pack-1";

    #[test]
    fn only_query_packs_get_a_request() {
        let body = serde_json::json!({"value": [
            {"id": PACK, "name": "pack-1", "location": "eastus"},
            {"id": "/subscriptions/x/resourceGroups/g/providers/Microsoft.Sql/servers/s"},
            {"id": format!("{PACK}/../../x")},
        ]})
        .to_string();
        let packs = read_packs(&body).unwrap();
        assert_eq!(packs.len(), 1);
        assert_eq!(packs[0].resource_group, "my group");
        let url = packs[0].queries_url().unwrap();
        assert!(url.starts_with(
            "https://management.azure.com/subscriptions/86dc51d3/resourceGroups/my%20group/"
        ));
        assert!(url.ends_with("/queries?api-version=2025-02-01&includeBody=true"));
        assert_eq!(packs[0].query_url("a/../b"), None);
        assert_eq!(packs_url("x/y?z"), None);
        assert!(read_packs("{}").is_err());
    }

    #[test]
    fn the_token_never_follows_a_foreign_next_link() {
        let link = |url: &str| next_link(&serde_json::json!({ "nextLink": url }).to_string());
        assert!(link("https://management.azure.com/x?$skipToken=a").is_some());
        for bad in [
            "http://management.azure.com/x",
            "https://management.azure.com.evil.example/x",
            "https://user@management.azure.com/x",
            "https://management.azure.com:8443/x",
        ] {
            assert_eq!(link(bad), None, "{bad}");
        }
        assert_eq!(next_link(r#"{"nextLink":null}"#), None);
    }

    #[test]
    fn reads_and_writes_pack_queries() {
        let sent = pack_query_body(
            " Errors ",
            "",
            "Logs\n| count",
            &["team: ops".to_string(), "daily".to_string()],
        );
        let sent: Value = serde_json::from_str(&sent).unwrap();
        assert_eq!(sent["properties"]["displayName"], "Errors");
        assert_eq!(sent["properties"]["tags"]["team"][0], "ops");
        assert_eq!(sent["properties"]["tags"]["label"][0], "daily");
        assert!(sent["properties"].get("description").is_none());
        let page = serde_json::json!({"value": [
            {"name": "id-1", "properties": sent["properties"]},
            {"name": "id-2", "properties": {"displayName": "no body"}},
        ]})
        .to_string();
        let (mut queries, unread) = read_pack_queries(&page).unwrap();
        queries[0].tags.sort();
        assert_eq!((queries.len(), unread), (1, 1));
        assert_eq!(queries[0].body, "Logs\n| count");
        assert_eq!(queries[0].tags, ["label: daily", "team: ops"]);
    }
}
