//! Governance data for the sample tenant ([`crate::sample`]). Synthetic,
//! and it shows every state: item-only access, a refused layer, row and
//! column rules, an unlabelled item, an unreadable workspace, settings that
//! are off or limited to groups, and an audit log with a refused statement.

use chrono::{DateTime, Duration, Utc};

use super::RowSet;
use super::audit::{AuditRecord, AuditSettings};
use super::error_map::settings;
use super::labels::{Domain, LabelReport, LabelledItem, WorkspaceLabels};
use super::restrictions::{RestrictionReport, SqlProbe, TableRule, TableRuleKind};
use super::security::{ItemReads, Layer};
use super::sql_grants::{GrantScope, RoleMember, SqlAccess, SqlGrant};
use super::tenant::{SwitchState, TenantSwitch};
use crate::access::{AccessFailure, AdminShares, Fetched};
use crate::endpoint::{EndpointKind, endpoint_kind};
use crate::model::{FactSource, Item, ItemType, ListingFailure};
use crate::sample::{
    DEV_GOLD, DEV_GOLD_SQL, DEV_REPORT, DEV_SCRATCH, DEV_WAREHOUSE, WS_DEV, WS_PROD, WS_RT,
    sample_inventory,
};
use crate::sample_access::sample_access;

const LABEL_CONFIDENTIAL: &str = "5b0c1d2e-0701-4f3a-8b4c-6d7e8f9a0b01";
const LABEL_GENERAL: &str = "5b0c1d2e-0702-4f3a-8b4c-6d7e8f9a0b02";
const DOMAIN_SALES: &str = "5b0c1d2e-0711-4f3a-8b4c-6d7e8f9a0b11";
const DOMAIN_RETAIL: &str = "5b0c1d2e-0712-4f3a-8b4c-6d7e8f9a0b12";

/// Names a person might have given the sample's labels.
pub const LABEL_NAMES: [(&str, &str); 2] = [
    (LABEL_CONFIDENTIAL, "Confidential"),
    (LABEL_GENERAL, "General"),
];

fn whole<T>(value: T) -> Layer<T> {
    Layer::Ready {
        value,
        complete: true,
    }
}

fn layer<T: Clone>(fetched: &Fetched<T>) -> Layer<T> {
    match fetched {
        Fetched::Ready { value, complete } => Layer::Ready {
            value: value.clone(),
            complete: *complete,
        },
        Fetched::Failed(f) => Layer::Failed(f.clone()),
        Fetched::NotChecked => Layer::NotRead,
    }
}

fn refused(message: &str, request_id: &str) -> AccessFailure {
    AccessFailure {
        kind: ListingFailure::NoAccess,
        code: Some("HTTP 403 InsufficientPrivileges".to_string()),
        request_id: Some(request_id.to_string()),
        message: message.to_string(),
    }
}

/// What reading `item` answers in the sample tenant.
pub fn sample_item_reads(item: &Item, admin: bool, now: DateTime<Utc>) -> ItemReads {
    let report = sample_access(now, admin);
    let workspace = report
        .workspaces
        .iter()
        .find(|w| w.workspace_id == item.key.workspace_id);
    let roles = workspace.map_or(Layer::NotRead, |w| layer(&w.roles));
    let shares = match &report.shares {
        AdminShares::Off => Layer::NotRead,
        AdminShares::Denied(f) => Layer::Failed(f.clone()),
        AdminShares::Read { items, .. } => items
            .iter()
            .find(|s| s.item == item.key)
            .map_or_else(|| whole(Vec::new()), |s| layer(&s.shares)),
    };
    let onelake = match item.item_type {
        ItemType::Lakehouse => {
            report
                .onelake
                .iter()
                .find(|l| l.item == item.key)
                .map_or(Layer::NotRead, |l| match layer(&l.roles) {
                    Layer::Ready { value, complete } => Layer::Ready {
                        value: value
                            .into_iter()
                            .map(|role| {
                                let rules = if role.constrained {
                                    sample_rules()
                                } else {
                                    Vec::new()
                                };
                                (role, rules)
                            })
                            .collect(),
                        complete,
                    },
                    Layer::Failed(f) => Layer::Failed(f),
                    Layer::NotRead => Layer::NotRead,
                    Layer::NotApplicable => Layer::NotApplicable,
                })
        }
        ItemType::SqlEndpoint => Layer::NotRead,
        _ => Layer::NotApplicable,
    };
    let sql = if endpoint_kind(&item.item_type) != Some(EndpointKind::Sql) {
        Layer::NotApplicable
    } else if has_sample_sql(item) {
        whole(sample_sql_access())
    } else {
        Layer::Failed(refused(
            "The SQL endpoint could not be read.",
            "sample-request-0403-sql",
        ))
    };
    ItemReads {
        item: item.clone(),
        workspace_name: workspace
            .map(|w| w.workspace_name.clone())
            .unwrap_or_default(),
        roles,
        shares,
        onelake,
        sql,
        source: FactSource::SampleData,
        observed_at: now,
    }
}

fn has_sample_sql(item: &Item) -> bool {
    [DEV_WAREHOUSE, DEV_GOLD, DEV_GOLD_SQL].contains(&item.key.item_id.as_str())
}

fn sample_rules() -> Vec<TableRule> {
    vec![
        TableRule {
            table: "/Tables/orders".to_string(),
            kind: TableRuleKind::Rows("select * from orders where region = 'West'".to_string()),
        },
        TableRule {
            table: "/Tables/daily_revenue".to_string(),
            kind: TableRuleKind::Columns(vec![
                "order_date".to_string(),
                "region".to_string(),
                "revenue".to_string(),
            ]),
        },
    ]
}

fn sample_sql_access() -> SqlAccess {
    let grant = |principal: &str, kind: &str, denied, permission: &str, scope| SqlGrant {
        principal: principal.to_string(),
        principal_type: kind.to_string(),
        denied,
        permission: permission.to_string(),
        scope,
    };
    SqlAccess {
        grants: vec![
            grant(
                "Larkspur Analysts",
                "EXTERNAL_GROUP",
                false,
                "SELECT",
                GrantScope::Schema("dbo".to_string()),
            ),
            grant(
                "Larkspur Analysts",
                "EXTERNAL_GROUP",
                true,
                "SELECT",
                GrantScope::Column("dbo.customers(email)".to_string()),
            ),
            grant(
                "auditor@partner.example",
                "EXTERNAL_USER",
                false,
                "SELECT",
                GrantScope::Object("dbo.orders".to_string()),
            ),
        ],
        members: vec![RoleMember {
            role: "db_datareader".to_string(),
            principal: "larkspur-ci-deploy".to_string(),
            principal_type: "EXTERNAL_USER".to_string(),
        }],
    }
}

/// The restriction check for an item: SQL evidence where the sample has a
/// SQL endpoint, and a probe the endpoint refuses.
pub fn sample_restrictions(reads: &ItemReads) -> RestrictionReport {
    let mut report = RestrictionReport::default();
    report.add_onelake(reads);
    if reads.sql == Layer::NotApplicable {
        return report;
    }
    let rows = |rows: &[[&str; 3]]| RowSet {
        columns: ["schema_name", "object_name", "detail", "active"]
            .map(str::to_string)
            .to_vec(),
        rows: rows
            .iter()
            .map(|r| {
                r.iter()
                    .chain(&["1"])
                    .map(|v| Some(v.to_string()))
                    .collect()
            })
            .collect(),
    };
    for probe in SqlProbe::ALL {
        let reply = if !has_sample_sql(&reads.item) {
            Err("The SQL endpoint could not be read.".to_string())
        } else {
            match probe {
                SqlProbe::RowPolicies => Ok(rows(&[["dbo", "orders", "RegionFilter"]])),
                SqlProbe::Masks => Ok(rows(&[["dbo", "customers", "phone"]])),
                SqlProbe::ColumnPermissions => Ok(rows(&[["dbo", "customers", "email"]])),
                SqlProbe::OneLakeRoles => Err(
                    "The SELECT permission was denied on the object 'database_principals'."
                        .to_string(),
                ),
            }
        };
        report.add_sql(probe, reply);
    }
    report
}

pub fn sample_labels(now: DateTime<Utc>, admin: bool) -> LabelReport {
    let inventory = sample_inventory(now);
    let workspaces = inventory
        .workspaces
        .iter()
        .map(|w| WorkspaceLabels {
            id: w.id.clone(),
            name: w.display_name.clone(),
            items: if w.id == WS_RT {
                Layer::Failed(refused(
                    "Listing items was refused.",
                    "sample-request-0403-labels",
                ))
            } else {
                whole(
                    inventory
                        .items
                        .iter()
                        .filter(|i| i.key.workspace_id == w.id)
                        .map(|i| LabelledItem {
                            key: i.key.clone(),
                            name: i.display_name.clone(),
                            item_type: i.item_type.clone(),
                            label_id: sample_label(i),
                        })
                        .collect(),
                )
            },
            domain: whole(match w.id.as_str() {
                WS_DEV | WS_PROD => Some(DOMAIN_RETAIL.to_string()),
                _ => None,
            }),
        })
        .collect();
    let domain = |id: &str, name: &str, parent: Option<&str>, label: Option<&str>, ws| Domain {
        id: id.to_string(),
        name: name.to_string(),
        description: None,
        parent_id: parent.map(str::to_string),
        default_label_id: label.map(str::to_string),
        workspaces: whole(ws),
    };
    LabelReport {
        workspaces,
        workspaces_whole: inventory.complete,
        domains: if admin {
            whole(vec![
                domain(DOMAIN_SALES, "Sales", None, Some(LABEL_GENERAL), Vec::new()),
                domain(
                    DOMAIN_RETAIL,
                    "Retail",
                    Some(DOMAIN_SALES),
                    Some(LABEL_CONFIDENTIAL),
                    vec![
                        (WS_DEV.to_string(), "Larkspur Sales [Dev]".to_string()),
                        (WS_PROD.to_string(), "Larkspur Sales [Prod]".to_string()),
                    ],
                ),
            ])
        } else {
            Layer::NotRead
        },
        source: FactSource::SampleData,
        observed_at: now,
    }
}

fn sample_label(item: &Item) -> Option<String> {
    let label = match (item.key.item_id.as_str(), &item.item_type) {
        (DEV_SCRATCH, _) => return None,
        (DEV_WAREHOUSE | DEV_GOLD | DEV_REPORT, _) => LABEL_CONFIDENTIAL,
        (_, ItemType::Lakehouse | ItemType::SemanticModel | ItemType::Report) => LABEL_GENERAL,
        _ => return None,
    };
    Some(label.to_string())
}

pub fn sample_switches() -> Vec<TenantSwitch> {
    let switch = |name: &str, title: &str, group: &str, state, overridable| TenantSwitch {
        name: name.to_string(),
        title: title.to_string(),
        group: Some(group.to_string()),
        state,
        overridable,
    };
    let only = |group: &str| SwitchState::Groups {
        only: vec![group.to_string()],
        except: Vec::new(),
    };
    vec![
        switch(
            "SampleServicePrincipalPublicApis",
            settings::SP_PUBLIC_APIS,
            "Developer settings",
            only("Larkspur Automation"),
            false,
        ),
        switch(
            "SampleServicePrincipalReadAdmin",
            settings::SP_READ_ADMIN,
            "Admin API settings",
            SwitchState::Off,
            false,
        ),
        switch(
            "SampleCreateItems",
            settings::CREATE_ITEMS,
            "Microsoft Fabric",
            SwitchState::Everyone,
            true,
        ),
        switch(
            "SampleOneLakeExternal",
            settings::ONELAKE_EXTERNAL,
            "OneLake settings",
            SwitchState::Off,
            false,
        ),
        switch(
            "SampleGitSync",
            settings::GIT_SYNC,
            "Git integration",
            only("Larkspur Data Engineers"),
            true,
        ),
        switch(
            "SampleCopilot",
            settings::COPILOT,
            "Copilot and Azure OpenAI Service",
            SwitchState::Groups {
                only: Vec::new(),
                except: vec!["Larkspur Contractors".to_string()],
            },
            true,
        ),
    ]
}

/// An error to try "Why was this refused?" with.
pub const SAMPLE_ERROR: &str = r#"HTTP 403 https://api.fabric.microsoft.com/v1/admin/tenantsettings {"errorCode":"InsufficientPrivileges","message":"The caller does not have sufficient permissions to perform the operation","requestId":"sample-request-0403-admin"}"#;

pub fn sample_audit_settings() -> AuditSettings {
    AuditSettings {
        enabled: true,
        retention_days: Some(90),
        groups: vec![
            "BATCH_COMPLETED_GROUP".to_string(),
            "SUCCESSFUL_DATABASE_AUTHENTICATION_GROUP".to_string(),
            "FAILED_DATABASE_AUTHENTICATION_GROUP".to_string(),
        ],
        predicate: None,
    }
}

pub fn sample_audit(now: DateTime<Utc>) -> Vec<AuditRecord> {
    let record =
        |minutes: i64, action: &str, allowed, who: &str, object: Option<&str>, sql: &str| {
            AuditRecord {
                time: (now - Duration::minutes(minutes))
                    .format("%Y-%m-%d %H:%M:%S")
                    .to_string(),
                sequence: 1,
                action: action.to_string(),
                allowed: Some(allowed),
                principal: Some(who.to_string()),
                database: Some("SalesWarehouse".to_string()),
                object: object.map(str::to_string),
                statement: (!sql.is_empty()).then(|| sql.to_string()),
                client_ip: Some("203.0.113.24".to_string()),
                application: Some("SQLLY".to_string()),
                duration_ms: Some((minutes * 7 % 900).to_string()),
                rows_returned: Some((minutes * 13 % 400).to_string()),
                rows_affected: Some("0".to_string()),
            }
        };
    vec![
        record(
            4,
            "BCM",
            true,
            "dana@larkspur.example",
            None,
            "SELECT region, SUM(revenue) FROM dbo.daily_revenue GROUP BY region",
        ),
        record(
            11,
            "BCM",
            false,
            "ravi@larkspur.example",
            Some("dbo.customers"),
            "SELECT email FROM dbo.customers",
        ),
        record(12, "DBAS", true, "ravi@larkspur.example", None, ""),
        record(
            38,
            "BCM",
            true,
            "larkspur-ci-deploy",
            Some("dbo.orders"),
            "INSERT INTO dbo.orders SELECT * FROM staging.orders",
        ),
        record(57, "DBAF", false, "auditor@partner.example", None, ""),
    ]
}

#[cfg(test)]
mod tests {
    use super::super::restrictions::Verdict;
    use super::super::security::{Gap, item_security};
    use super::*;

    fn item(id: &str) -> Item {
        sample_inventory(DateTime::UNIX_EPOCH)
            .items
            .into_iter()
            .find(|i| i.key.item_id == id)
            .unwrap()
    }

    #[test]
    fn the_sample_shows_item_only_access_and_gaps() {
        let reads = sample_item_reads(&item(DEV_REPORT), true, DateTime::UNIX_EPOCH);
        let out = item_security(&reads);
        assert!(out.principals.iter().any(|p| p.item_only));
        assert!(out.gaps.iter().any(|g| matches!(g, Gap::GroupMembers(_))));
    }

    #[test]
    fn the_sample_lakehouse_has_restrictions_from_both_sources() {
        let reads = sample_item_reads(&item(DEV_GOLD), false, DateTime::UNIX_EPOCH);
        let report = sample_restrictions(&reads);
        assert_eq!(report.verdict(), Verdict::MayBeRestricted);
        assert_eq!(report.evidence.len(), 5);
        assert_eq!(report.checks.len(), 5);
    }

    #[test]
    fn the_sample_has_labelled_and_unlabelled_items() {
        let report = sample_labels(DateTime::UNIX_EPOCH, true);
        assert!(report.is_partial());
        assert!(report.items().any(|(_, i)| i.label_id.is_none()));
        assert_eq!(report.label_counts().len(), 2);
        assert_eq!(report.domain_rows().len(), 2);
    }
}
