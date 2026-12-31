//! `sqlly-cli fabric discover`: finding Fabric items and the right way to connect to them.

use clap::{Args, Subcommand};
use sqlly_fabric::ResourceKey;
use sqlly_fabric::discover::audience::Audience;
use sqlly_fabric::discover::catalog::CatalogQuery;
use sqlly_fabric::discover::onelake_endpoints::get_item_endpoints;
use sqlly_fabric::discover::report::{
    Report, audiences_report, check_report, domains_report, endpoints_report, search_report,
    snapshots_report,
};
use sqlly_fabric::discover::{sample, sqlly_link};
use sqlly_fabric::plane::Plane;
use sqlly_fabric::rest::FabricClient;
use sqlly_fabric::sample::sample_inventory;

use super::{CmdContext, OutputFormat, ReqwestTransport, TokioSleeper, require_token};

#[derive(Args, Debug)]
pub struct DiscoverArgs {
    #[command(subcommand)]
    command: DiscoverCommand,
}

#[derive(Subcommand, Debug)]
enum DiscoverCommand {
    /// Search the whole tenant's catalog for items and tables.
    Search {
        /// What to look for in names and descriptions.
        text: String,
        /// Only these item types, such as Lakehouse or Warehouse.
        #[arg(long = "type", value_name = "TYPE")]
        types: Vec<String>,
        /// Only these workspace IDs (at most 12).
        #[arg(long = "workspace-id", value_name = "ID")]
        workspaces: Vec<String>,
        /// Most results to read.
        #[arg(long, default_value_t = 100)]
        max: usize,
    },
    /// List the endpoints Fabric publishes for an item. Needs a OneLake token.
    Endpoints {
        #[arg(long, value_name = "ID")]
        workspace_id: String,
        #[arg(long, value_name = "ID")]
        item_id: String,
    },
    /// List workspaces under their domains, with region and private addresses.
    Domains,
    /// List the warehouse snapshots of a workspace.
    Snapshots {
        #[arg(long, value_name = "ID")]
        workspace_id: String,
    },
    /// Explain a connection string, server name or connection error.
    Check {
        /// The text, or - to read it from standard input, which keeps a
        /// password out of the shell history.
        text: String,
    },
    /// Show which token each Fabric service takes, and what yours are for.
    Audiences,
    /// Print a link that opens a workspace or item in SQLLY.
    Link {
        #[arg(long, value_name = "ID")]
        workspace_id: String,
        #[arg(long, value_name = "ID")]
        item_id: Option<String>,
    },
}

fn render(report: &Report, format: OutputFormat) -> Result<String, String> {
    match format {
        OutputFormat::Json => {
            serde_json::to_string_pretty(&report.to_json()).map_err(|e| e.to_string())
        }
        OutputFormat::Csv => Ok(report.to_csv()),
        OutputFormat::Markdown => Ok(report.to_markdown()),
        _ => Err("this command writes json, csv or markdown".into()),
    }
}

pub(crate) async fn run(args: DiscoverArgs, ctx: &CmdContext) -> Result<String, String> {
    let report = match args.command {
        DiscoverCommand::Search {
            text,
            types,
            workspaces,
            max,
        } => {
            let query = CatalogQuery {
                text,
                item_types: types,
                workspace_ids: workspaces,
            };
            query.body().map_err(|e| e.to_string())?;
            let result = if ctx.sample {
                sample::sample_search(&sample_inventory(ctx.now), &query)
            } else {
                let token = require_token(&ctx.token, "--token", "FABRIC_TOKEN")?;
                let transport = ReqwestTransport::new()?;
                FabricClient::new(&transport, &TokioSleeper, &token)
                    .search_catalog(&query, max)
                    .await
                    .map_err(|e| e.to_string())?
            };
            search_report(&result)
        }
        DiscoverCommand::Endpoints {
            workspace_id,
            item_id,
        } => {
            let key = ResourceKey {
                workspace_id,
                item_id,
            };
            let found = if ctx.sample {
                sample::sample_item_endpoints(&sample_inventory(ctx.now), &key)
                    .ok_or("the sample tenant has no endpoints for that item")?
            } else {
                let token = require_token(&ctx.onelake_token, "--onelake-token", "ONELAKE_TOKEN")?;
                let transport = ReqwestTransport::new()?;
                let client =
                    FabricClient::for_plane(Plane::OneLake, &transport, &TokioSleeper, &token);
                get_item_endpoints(client, &key)
                    .await
                    .map_err(|e| e.to_string())?
            };
            endpoints_report(&found)
        }
        DiscoverCommand::Domains => {
            if ctx.sample {
                let details = sample::sample_workspace_details(&sample_inventory(ctx.now));
                domains_report(&details, Ok(&sample::sample_domains()), true)
            } else {
                let token = require_token(&ctx.token, "--token", "FABRIC_TOKEN")?;
                let transport = ReqwestTransport::new()?;
                let client = FabricClient::new(&transport, &TokioSleeper, &token);
                let workspaces = client
                    .list_workspace_details()
                    .await
                    .map_err(|e| e.to_string())?;
                match client.list_domains().await {
                    Ok(domains) => domains_report(
                        &workspaces.items,
                        Ok(&domains.items),
                        workspaces.complete && domains.complete,
                    ),
                    Err(e) => {
                        domains_report(&workspaces.items, Err(&e.to_string()), workspaces.complete)
                    }
                }
            }
        }
        DiscoverCommand::Snapshots { workspace_id } => {
            if ctx.sample {
                snapshots_report(&sample::sample_snapshots(ctx.now), true)
            } else {
                let token = require_token(&ctx.token, "--token", "FABRIC_TOKEN")?;
                let transport = ReqwestTransport::new()?;
                let found = FabricClient::new(&transport, &TokioSleeper, &token)
                    .list_warehouse_snapshots(&workspace_id)
                    .await
                    .map_err(|e| e.to_string())?;
                snapshots_report(&found.items, found.complete)
            }
        }
        DiscoverCommand::Check { text } => {
            let text = if text == "-" {
                std::io::read_to_string(std::io::stdin()).map_err(|e| e.to_string())?
            } else {
                text
            };
            check_report(&text)
        }
        DiscoverCommand::Audiences => {
            let fabric = require_token(&ctx.token, "--token", "FABRIC_TOKEN").ok();
            let onelake =
                require_token(&ctx.onelake_token, "--onelake-token", "ONELAKE_TOKEN").ok();
            let held: Vec<(&str, Audience, &str)> = [
                ("FABRIC_TOKEN", Audience::FabricRest, &fabric),
                ("ONELAKE_TOKEN", Audience::Storage, &onelake),
            ]
            .into_iter()
            .filter_map(|(name, needed, token)| Some((name, needed, token.as_deref()?)))
            .collect();
            audiences_report(&held, ctx.now)
        }
        DiscoverCommand::Link {
            workspace_id,
            item_id,
        } => return Ok(sqlly_link(&workspace_id, item_id.as_deref())),
    };
    render(&report, ctx.format)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> CmdContext {
        CmdContext {
            sample: true,
            token: None,
            onelake_token: None,
            format: OutputFormat::Json,
            now: chrono::DateTime::from_timestamp(1_790_000_000, 0).unwrap(),
        }
    }

    #[tokio::test]
    async fn the_sample_tenant_answers_without_a_token() {
        for command in [
            DiscoverCommand::Search {
                text: "orders".into(),
                types: vec![],
                workspaces: vec![],
                max: 10,
            },
            DiscoverCommand::Domains,
            DiscoverCommand::Snapshots {
                workspace_id: "any".into(),
            },
        ] {
            let out = run(DiscoverArgs { command }, &ctx()).await.unwrap();
            let v: serde_json::Value = serde_json::from_str(&out).unwrap();
            assert!(!v["rows"].as_array().unwrap().is_empty());
        }
    }
}
