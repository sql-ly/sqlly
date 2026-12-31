//! Discover results as tables for the command line and MCP: JSON, CSV or
//! Markdown from one set of rows.

use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};

use super::access::write_support;
use super::audience::{Audience, TokenClaims};
use super::catalog::CatalogResult;
use super::diagnose::diagnose;
use super::host::{ado_net_string, check_string, looks_like_connection_string};
use super::onelake_endpoints::ItemEndpoints;
use super::snapshots::WarehouseSnapshot;
use super::workspaces::{Domain, DomainName, WorkspaceDetail, group_by_domain, regions};
use crate::export::{csv_field, csv_notice};
use crate::model::ItemType;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    pub title: &'static str,
    /// What the rows leave out or need explained.
    pub notes: Vec<String>,
    pub columns: Vec<&'static str>,
    pub rows: Vec<Vec<String>>,
}

impl Report {
    pub fn to_json(&self) -> Value {
        let rows: Vec<Value> = self
            .rows
            .iter()
            .map(|row| {
                let object: Map<String, Value> = self
                    .columns
                    .iter()
                    .zip(row)
                    .map(|(column, cell)| {
                        let value = if cell.is_empty() {
                            Value::Null
                        } else {
                            Value::String(cell.clone())
                        };
                        ((*column).to_string(), value)
                    })
                    .collect();
                Value::Object(object)
            })
            .collect();
        json!({ "title": self.title, "notes": self.notes, "rows": rows })
    }

    pub fn to_csv(&self) -> String {
        // Notes first: they say when the list is short.
        let mut out: String = self.notes.iter().map(|n| csv_notice(n)).collect();
        out.push_str(&self.columns.join(","));
        out.push('\n');
        for row in &self.rows {
            let cells: Vec<String> = row.iter().map(|c| csv_field(c)).collect();
            out.push_str(&cells.join(","));
            out.push('\n');
        }
        out
    }

    pub fn to_markdown(&self) -> String {
        let cell = |text: &str| {
            text.replace('\\', "\\\\")
                .replace('|', "\\|")
                .replace(['\r', '\n'], " ")
        };
        let mut out = format!("## {}\n\n", self.title);
        for note in &self.notes {
            out.push_str(&format!("{note}\n\n"));
        }
        if self.rows.is_empty() {
            return out;
        }
        out.push_str(&format!("| {} |\n", self.columns.join(" | ")));
        out.push_str(&format!("|{}\n", " --- |".repeat(self.columns.len())));
        for row in &self.rows {
            let cells: Vec<String> = row.iter().map(|c| cell(c)).collect();
            out.push_str(&format!("| {} |\n", cells.join(" | ")));
        }
        out
    }
}

fn writes(item_type: &str) -> String {
    write_support(&ItemType::from_api(item_type))
        .map(|w| w.as_str().to_string())
        .unwrap_or_default()
}

pub fn search_report(result: &CatalogResult) -> Report {
    let mut notes = Vec::new();
    if result.hits.is_empty() {
        notes.push(
            "Nothing found. The search covers only what this account may see, and new items can take a while to appear.".to_string(),
        );
    } else if !result.complete {
        notes.push("There are more results than were read. Search for something narrower.".into());
    }
    Report {
        title: "Fabric catalog search",
        notes,
        columns: vec![
            "name",
            "type",
            "workspace",
            "in_item",
            "writes",
            "endorsement",
            "sensitivity",
            "workspace_id",
            "id",
        ],
        rows: result
            .hits
            .iter()
            .map(|h| {
                let connect_type = h
                    .parent
                    .as_ref()
                    .and_then(|p| p.item_type.as_deref())
                    .unwrap_or(&h.item_type);
                vec![
                    h.name.clone(),
                    h.item_type.clone(),
                    h.workspace
                        .as_ref()
                        .map(|w| w.name.clone())
                        .unwrap_or_default(),
                    h.parent
                        .as_ref()
                        .map(|p| p.name.clone())
                        .unwrap_or_default(),
                    writes(connect_type),
                    h.endorsement.clone().unwrap_or_default(),
                    h.sensitivity_label.clone().unwrap_or_default(),
                    h.workspace
                        .as_ref()
                        .map(|w| w.id.clone())
                        .unwrap_or_default(),
                    h.id.clone(),
                ]
            })
            .collect(),
    }
}

/// `domains` is `Err(reason)` when only the workspaces could be read.
pub fn domains_report(
    workspaces: &[WorkspaceDetail],
    domains: Result<&[Domain], &str>,
    complete: bool,
) -> Report {
    let mut notes = Vec::new();
    let list = domains.unwrap_or_else(|reason| {
        notes.push(format!("The domains could not be read: {reason}"));
        &[]
    });
    if !complete {
        notes.push("The list is not complete.".to_string());
    }
    let regions = regions(workspaces);
    if regions.len() > 1 {
        notes.push(format!(
            "These workspaces are on capacities in several regions: {}. Reading data from one into another crosses regions.",
            regions.join(", ")
        ));
    }
    let rows = group_by_domain(workspaces, list)
        .into_iter()
        .flat_map(|group| {
            let domain = match group.domain {
                DomainName::Named(name) => name,
                DomainName::Unlisted(id) => id,
                DomainName::None => String::new(),
            };
            group.workspaces.into_iter().map(move |w| {
                vec![
                    domain.clone(),
                    w.name,
                    w.region.unwrap_or_default(),
                    w.id,
                    w.api_endpoint.unwrap_or_default(),
                    w.dfs_endpoint.unwrap_or_default(),
                ]
            })
        })
        .collect();
    Report {
        title: "Workspaces by domain",
        notes,
        columns: vec![
            "domain",
            "workspace",
            "region",
            "workspace_id",
            "api_endpoint",
            "onelake_endpoint",
        ],
        rows,
    }
}

pub fn snapshots_report(snapshots: &[WarehouseSnapshot], complete: bool) -> Report {
    let mut notes = Vec::new();
    if snapshots.is_empty() {
        notes.push("This workspace has no warehouse snapshots.".to_string());
    }
    if !complete {
        notes.push("The list is not complete.".to_string());
    }
    Report {
        title: "Warehouse snapshots",
        notes,
        columns: vec!["name", "as_of", "warehouse_id", "id"],
        rows: snapshots
            .iter()
            .map(|s| {
                vec![
                    s.name.clone(),
                    s.as_of
                        .map(|t| t.format("%Y-%m-%dT%H:%M:%SZ").to_string())
                        .unwrap_or_default(),
                    s.parent_warehouse_id.clone().unwrap_or_default(),
                    s.key.item_id.clone(),
                ]
            })
            .collect(),
    }
}

pub fn endpoints_report(found: &ItemEndpoints) -> Report {
    let mut notes = Vec::new();
    if let Some(engine) = found.recommended() {
        notes.push(format!("Fabric recommends {} for this item.", engine.name));
    }
    if let Some(sql) = found.sql() {
        notes.push(format!(
            "Connection string: {}",
            ado_net_string(&sql.host, sql.port, &sql.database)
        ));
    }
    if found.engines.is_empty() {
        notes.push("Fabric lists no endpoints for this item.".to_string());
    }
    Report {
        title: "Item endpoints",
        notes,
        columns: vec!["engine", "kind", "address", "database", "token_audience"],
        rows: found
            .engines
            .iter()
            .flat_map(|engine| {
                engine
                    .endpoints
                    .iter()
                    .map(|e| (e, e.kind.clone()))
                    .chain(
                        engine
                            .mcp_servers
                            .iter()
                            .map(|e| (e, format!("MCP server {}", e.kind))),
                    )
                    .map(move |(e, kind)| {
                        vec![
                            engine.name.clone(),
                            kind,
                            e.address.clone(),
                            e.database.clone().unwrap_or_default(),
                            e.audience.clone().unwrap_or_default(),
                        ]
                    })
            })
            .collect(),
    }
}

/// What a pasted connection string, server name or error says. The text is
/// only read here, never sent, and a password in it is not repeated.
pub fn check_report(text: &str) -> Report {
    let mut report = Report {
        title: "Connection check",
        notes: Vec::new(),
        columns: vec!["finding", "meaning"],
        rows: Vec::new(),
    };
    if !looks_like_connection_string(text) {
        report.rows = diagnose(text)
            .iter()
            .map(|c| vec![c.key().to_string(), c.text()])
            .collect();
        if report.rows.is_empty() {
            report.notes.push(
                "This is not a connection string or an error SQLLY can explain for certain.".into(),
            );
        }
        return report;
    }
    let checked = check_string(text);
    if let Some(host) = &checked.host {
        report.rows.push(vec![
            "server_kind".into(),
            if host.private_link {
                format!("{} (private link address)", host.kind.as_str())
            } else {
                host.kind.as_str().to_string()
            },
        ]);
    }
    report.rows.extend(
        checked
            .notes
            .iter()
            .map(|n| vec![n.key().to_string(), n.text()]),
    );
    report
        .rows
        .push(vec!["cleaned".into(), checked.cleaned.clone()]);
    report
}

/// The token each service takes. `tokens` are named tokens the caller holds
/// with the service each is used for; only what they are for and when they
/// expire is reported.
pub fn audiences_report(tokens: &[(&str, Audience, &str)], now: DateTime<Utc>) -> Report {
    let notes = tokens
        .iter()
        .map(|(name, needed, token)| match TokenClaims::read(token) {
            Err(_) => format!("{name} is not a readable access token."),
            Ok(claims) => {
                let when = claims.expires_at.format("%Y-%m-%d %H:%M UTC");
                let expiry = if claims.is_expired(now) {
                    format!("expired at {when}")
                } else {
                    format!("expires at {when}")
                };
                match claims.wrong_audience(needed.resource()) {
                    Some((have, need)) => format!(
                        "{name} is for {}, but SQLLY uses it for {}. It {expiry}.",
                        have.label(),
                        need.label()
                    ),
                    None => format!("{name} is for {}. It {expiry}.", claims.audience),
                }
            }
        })
        .collect();
    Report {
        title: "Token audiences",
        notes,
        columns: vec!["service", "resource", "azure_cli"],
        rows: Audience::ALL
            .iter()
            .map(|a| {
                vec![
                    a.label().to_string(),
                    a.resource().to_string(),
                    format!(
                        "az account get-access-token --resource {} --query accessToken -o tsv",
                        a.resource()
                    ),
                ]
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discover::catalog::CatalogQuery;
    use crate::discover::sample::{sample_domains, sample_search, sample_workspace_details};
    use crate::sample::sample_inventory;

    #[test]
    fn a_report_reads_the_same_in_every_format() {
        let inventory = sample_inventory(Utc::now());
        let query = CatalogQuery {
            text: "orders".into(),
            item_types: vec!["Table".into()],
            workspace_ids: Vec::new(),
        };
        let r = search_report(&sample_search(&inventory, &query));
        assert_eq!(r.to_json()["rows"][0]["type"], "Table");
        // Writes follow the lakehouse the table is in.
        assert_eq!(r.to_json()["rows"][0]["writes"], "tables_read_only");
        assert_eq!(r.to_csv().lines().count(), 2);
        assert!(r.to_markdown().contains("| name | type |"));
    }

    #[test]
    fn unread_domains_are_said_not_hidden() {
        let details = sample_workspace_details(&sample_inventory(Utc::now()));
        let r = domains_report(&details, Err("no access"), true);
        assert!(r.notes[0].contains("no access"));
        assert!(r.to_csv().lines().next().unwrap().contains("no access"));
        assert_eq!(r.rows.len(), details.len());
        // The sample's other region is in a workspace this user cannot read.
        let mut details = details;
        details[0].region = Some("North Europe".into());
        let r = domains_report(&details, Ok(&sample_domains()), true);
        assert!(r.notes[0].contains("several regions"));
    }

    #[test]
    fn a_check_never_repeats_a_password() {
        let r =
            check_report("Server=x.datawarehouse.fabric.microsoft.com;Password=hunter2;Database=d");
        assert!(!r.to_json().to_string().contains("hunter2"));
        assert!(!check_report("nothing known").notes.is_empty());
    }

    #[test]
    fn a_held_token_is_described_but_not_shown() {
        use base64::Engine;
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(r#"{"aud":"https://storage.azure.com","exp":1700000000}"#);
        let token = format!("e30.{payload}.sig");
        let r = audiences_report(
            &[("FABRIC_TOKEN", Audience::FabricRest, token.as_str())],
            DateTime::from_timestamp(1_800_000_000, 0).unwrap(),
        );
        assert!(r.notes[0].contains("OneLake") && r.notes[0].contains("expired"));
        assert!(!r.to_markdown().contains(&payload));
    }
}
