//! `sqlly fabric governance`: who reaches an item, what may hold data back,
//! labels, domains, tenant settings and SQL audit. Read-only.

use chrono::{DateTime, Duration, Utc};
use clap::{Args, Subcommand};
use sqlly_fabric::export::ExportFormat;
use sqlly_fabric::governance::audit::{AuditQuery, AuditSettings};
use sqlly_fabric::governance::error_map::{ServiceError, diagnose};
use sqlly_fabric::governance::export::{
    Sheet, audit_sheet, diagnosis_sheet, label_sheets, render, restriction_sheet, security_sheet,
    switch_sheet,
};
use sqlly_fabric::governance::restrictions::RestrictionReport;
use sqlly_fabric::governance::sample as demo;
use sqlly_fabric::governance::security::item_security;
use sqlly_fabric::rest::{FabricClient, FabricTransport, Sleeper};
use sqlly_fabric::sample::sample_inventory;
use sqlly_fabric::{Item, ItemType};

use super::{CmdContext, OutputFormat, ReqwestTransport, TokioSleeper, require_token};

#[derive(Args, Debug)]
pub struct GovernanceArgs {
    #[command(subcommand)]
    command: GovernanceCommand,
}

#[derive(Subcommand, Debug)]
enum GovernanceCommand {
    /// Everyone who reaches one item, what may restrict its data, and what
    /// could not be read.
    Access {
        /// Workspace ID.
        #[arg(long)]
        workspace: String,
        /// Item ID or name.
        #[arg(long)]
        item: String,
        /// Also read item permissions through the admin API (needs a Fabric
        /// administrator).
        #[arg(long)]
        admin: bool,
    },
    /// Sensitivity label IDs on items, and the domains workspaces are in.
    Labels {
        /// Also list the tenant's domains (needs a Fabric administrator).
        #[arg(long)]
        admin: bool,
    },
    /// Tenant settings and the groups they apply to (needs a Fabric
    /// administrator).
    Settings {
        /// Only settings whose title, name or group contains this text.
        #[arg(long, default_value = "")]
        search: String,
    },
    /// What a Fabric error says about its cause.
    Explain {
        /// The error: its JSON body, or a line with its code or status.
        error: String,
        /// Also read the tenant settings, to show the state of the ones
        /// worth checking (needs a Fabric administrator).
        #[arg(long)]
        admin: bool,
    },
    /// Whether SQL auditing is on for an item, and the query that reads its
    /// log. Run the query on the item's own SQL connection.
    Audit {
        /// Workspace ID.
        #[arg(long)]
        workspace: String,
        /// Item ID or name. For a lakehouse, use its SQL analytics endpoint.
        #[arg(long)]
        item: String,
        /// Start of the range, as in 2026-05-01T08:00:00Z. Defaults to 24
        /// hours before the end.
        #[arg(long)]
        from: Option<DateTime<Utc>>,
        /// End of the range. Defaults to now.
        #[arg(long)]
        to: Option<DateTime<Utc>>,
        /// Only records of people or apps whose name contains this.
        #[arg(long, default_value = "")]
        principal: String,
        /// Only records on objects whose name contains this.
        #[arg(long, default_value = "")]
        object: String,
        /// Only records whose permission check failed.
        #[arg(long)]
        denied: bool,
        /// Most records to read.
        #[arg(long, default_value_t = 1000)]
        limit: usize,
    },
}

fn export_format(format: OutputFormat) -> Result<ExportFormat, String> {
    match format {
        OutputFormat::Json => Ok(ExportFormat::Json),
        OutputFormat::Csv => Ok(ExportFormat::Csv),
        OutputFormat::Markdown => Ok(ExportFormat::Markdown),
        _ => Err("governance commands print json, csv or markdown".to_string()),
    }
}

pub(crate) fn find_item(items: Vec<Item>, wanted: &str) -> Result<Item, String> {
    if let Some(item) = items
        .iter()
        .find(|i| i.key.item_id.eq_ignore_ascii_case(wanted))
    {
        return Ok(item.clone());
    }
    let mut named: Vec<Item> = items
        .into_iter()
        .filter(|i| i.display_name.eq_ignore_ascii_case(wanted))
        .collect();
    match named.len() {
        0 => Err(format!(
            "no item '{wanted}' in the items that could be read"
        )),
        1 => Ok(named.remove(0)),
        n => Err(format!("{n} items are named '{wanted}'; pass the item ID")),
    }
}

/// What the item's own settings reply says, as a sheet.
pub(crate) fn audit_settings_sheet(settings: &AuditSettings) -> Sheet {
    let retention = match settings.retention_days {
        Some(0) => "no limit".to_string(),
        Some(days) => format!("{days} days"),
        None => "not reported".to_string(),
    };
    let mut notes = Vec::new();
    if !settings.enabled {
        notes.push("Auditing is off: nothing is being recorded now.".to_string());
    }
    if let Some(p) = &settings.predicate {
        notes.push(format!("Events outside this filter are not recorded: {p}"));
    }
    Sheet {
        title: "SQL audit settings".to_string(),
        columns: vec!["state", "retention", "recorded_events"],
        rows: vec![vec![
            if settings.enabled { "on" } else { "off" }.to_string(),
            retention,
            settings.groups.join(", "),
        ]],
        notes,
    }
}

pub(crate) async fn run(args: GovernanceArgs, ctx: &CmdContext) -> Result<String, String> {
    let format = export_format(ctx.format)?;
    if ctx.sample {
        return run_sample(args.command, ctx, format);
    }
    if let GovernanceCommand::Explain {
        error,
        admin: false,
    } = &args.command
    {
        return Ok(render(&[explain(error, None)?], format));
    }
    let bearer = require_token(&ctx.token, "--token", "FABRIC_TOKEN")?;
    let transport = ReqwestTransport::new()?;
    let sleeper = TokioSleeper;
    let client = FabricClient::new(&transport, &sleeper, &bearer);
    run_live(args.command, &client, ctx.now, format).await
}

fn explain(
    text: &str,
    switches: Option<&[sqlly_fabric::governance::tenant::TenantSwitch]>,
) -> Result<Sheet, String> {
    let error = ServiceError::parse(text)
        .ok_or("the text holds no Fabric error code and no HTTP status")?;
    Ok(diagnosis_sheet(&error, &diagnose(&error, switches)))
}

fn run_sample(
    command: GovernanceCommand,
    ctx: &CmdContext,
    format: ExportFormat,
) -> Result<String, String> {
    let sheets = match command {
        GovernanceCommand::Access {
            workspace,
            item,
            admin,
        } => {
            let items = sample_inventory(ctx.now)
                .items
                .into_iter()
                .filter(|i| i.key.workspace_id.eq_ignore_ascii_case(&workspace))
                .collect();
            let reads = demo::sample_item_reads(&find_item(items, &item)?, admin, ctx.now);
            vec![
                security_sheet(&item_security(&reads)),
                restriction_sheet(&demo::sample_restrictions(&reads)),
            ]
        }
        GovernanceCommand::Labels { admin } => label_sheets(&demo::sample_labels(ctx.now, admin)),
        GovernanceCommand::Settings { search } => {
            let mut switches = demo::sample_switches();
            switches.retain(|s| s.matches(&search));
            vec![switch_sheet(&switches, true)]
        }
        GovernanceCommand::Explain { error, admin } => {
            let switches = demo::sample_switches();
            vec![explain(&error, admin.then_some(switches.as_slice()))?]
        }
        GovernanceCommand::Audit { .. } => vec![
            audit_settings_sheet(&demo::sample_audit_settings()),
            audit_sheet(&demo::sample_audit(ctx.now), true),
        ],
    };
    Ok(render(&sheets, format))
}

async fn run_live<T: FabricTransport, S: Sleeper>(
    command: GovernanceCommand,
    client: &FabricClient<'_, T, S>,
    now: DateTime<Utc>,
    format: ExportFormat,
) -> Result<String, String> {
    let sheets = match command {
        GovernanceCommand::Access {
            workspace,
            item,
            admin,
        } => {
            let items = client
                .list_items(&workspace)
                .await
                .map_err(|e| e.to_string())?;
            let item = find_item(items.items, &item)?;
            let reads = client.load_item_reads(&item, &workspace, admin, now).await;
            let mut restrictions = RestrictionReport::default();
            restrictions.add_onelake(&reads);
            restrictions.add_sql_not_read(&reads);
            vec![
                security_sheet(&item_security(&reads)),
                restriction_sheet(&restrictions),
            ]
        }
        GovernanceCommand::Labels { admin } => {
            let inventory = client
                .load_inventory(now)
                .await
                .map_err(|e| e.to_string())?;
            label_sheets(&client.load_labels(&inventory, admin, now).await)
        }
        GovernanceCommand::Settings { search } => {
            let pages = client.list_tenant_switches().await.map_err(|e| {
                let why = diagnosis_sheet(&e.service, &diagnose(&e.service, None));
                format!("{}\n{}", e.error, why.notes.join("\n"))
            })?;
            let mut switches = pages.items;
            switches.retain(|s| s.matches(&search));
            vec![switch_sheet(&switches, pages.complete)]
        }
        GovernanceCommand::Explain { error, .. } => match client.list_tenant_switches().await {
            Ok(pages) => vec![explain(&error, Some(&pages.items))?],
            Err(e) => {
                let mut sheet = explain(&error, None)?;
                sheet
                    .notes
                    .push(format!("Tenant settings could not be read: {}", e.error));
                vec![sheet]
            }
        },
        GovernanceCommand::Audit {
            workspace,
            item,
            from,
            to,
            principal,
            object,
            denied,
            limit,
        } => {
            let items = client
                .list_items(&workspace)
                .await
                .map_err(|e| e.to_string())?;
            let item = find_item(items.items, &item)?;
            if matches!(
                item.item_type,
                ItemType::Lakehouse | ItemType::MirroredDatabase
            ) {
                return Err(
                    "its audit log belongs to the SQL analytics endpoint; pass that item's ID"
                        .to_string(),
                );
            }
            let to = to.unwrap_or(now);
            let query = AuditQuery {
                workspace_id: item.key.workspace_id.clone(),
                item_id: item.key.item_id.clone(),
                from: from.unwrap_or(to - Duration::hours(24)),
                to,
                principal,
                object,
                statement: String::new(),
                denied_only: denied,
                limit,
            };
            let sql = query.sql().map_err(|e| e.to_string())?;
            let mut sheet = match client
                .audit_settings(&item.key.workspace_id, &item.key.item_id, &item.item_type)
                .await
            {
                Ok(settings) => audit_settings_sheet(&settings),
                Err(e) => Sheet {
                    title: "SQL audit settings".to_string(),
                    columns: Vec::new(),
                    rows: Vec::new(),
                    notes: vec![format!("The settings could not be read: {}", e.error)],
                },
            };
            sheet
                .notes
                .push(sqlly_fabric::governance::export::AUDIT_CAVEAT.to_string());
            vec![
                sheet,
                Sheet {
                    title: "Query to run on the item's SQL connection".to_string(),
                    columns: vec!["sql"],
                    rows: vec![vec![sql]],
                    notes: Vec::new(),
                },
            ]
        }
    };
    Ok(render(&sheets, format))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> CmdContext {
        CmdContext {
            sample: true,
            token: None,
            onelake_token: None,
            format: OutputFormat::Markdown,
            now: DateTime::UNIX_EPOCH,
        }
    }

    fn sample(command: GovernanceCommand) -> Result<String, String> {
        run_sample(command, &ctx(), ExportFormat::Markdown)
    }

    #[test]
    fn sample_access_states_its_gaps() {
        let item = sample_inventory(DateTime::UNIX_EPOCH).items.remove(0);
        let text = sample(GovernanceCommand::Access {
            workspace: item.key.workspace_id.clone(),
            item: item.key.item_id.clone(),
            admin: false,
        })
        .unwrap();
        assert!(text.contains("Access may be wider than shown."));
        assert!(text.contains("admin API"));
    }

    #[test]
    fn an_ambiguous_name_asks_for_the_id() {
        let items = sample_inventory(DateTime::UNIX_EPOCH).items;
        assert!(
            find_item(items.clone(), "GoldLakehouse")
                .unwrap_err()
                .contains("item ID")
        );
        assert!(find_item(items, "nothing").is_err());
    }

    #[test]
    fn explain_needs_a_code_or_status() {
        let ask = |error: &str| {
            sample(GovernanceCommand::Explain {
                error: error.to_string(),
                admin: true,
            })
        };
        assert!(ask("it broke").is_err());
        assert!(
            ask("TenantSwitchDisabled")
                .unwrap()
                .contains("turned this feature off")
        );
    }

    #[test]
    fn chart_formats_are_refused() {
        assert!(export_format(OutputFormat::Mermaid).is_err());
    }
}
