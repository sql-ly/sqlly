//! Access, connections and gateways for the synthetic "Larkspur Outfitters"
//! sample tenant ([`crate::sample`]). Deterministic and labeled
//! `FactSource::SampleData`; it exercises every Access and connections state:
//! users, groups and a service principal in role assignments, a workspace
//! whose role assignments are refused (403 with a request ID), a lakehouse
//! with OneLake data access roles, cloud, gateway and VNet connections (one
//! used by a sample pipeline, others unused), a personal gateway with no
//! name or member count, and admin item shares including a refused item.

use chrono::{DateTime, Utc};

use crate::access::{
    AccessFailure, AccessReport, AdminShares, DataAccessRole, Fetched, ItemMember, ItemShare,
    ItemShares, LakehouseRoles, Principal, PrincipalType, RoleAssignment, WorkspaceAccess,
    WorkspaceRole,
};
use crate::connections::{Connection, ConnectionsReport, Gateway};
use crate::model::{FactSource, ItemType, ListingFailure, ResourceKey};
// Workspaces and items of the sample inventory: declared once, in
// `sample.rs`.
use crate::sample::{
    CAPACITY, DEV_BRONZE, DEV_GOLD, DEV_REPORT, DEV_SALES, DEV_SILVER, PROD_GOLD, PROD_SALES,
    WS_DEV, WS_FINANCE, WS_PROD, WS_RT,
};

/// The on-premises SQL Server connection SilverIngest copies from. Its ID is
/// in the sample pipeline definition.
pub const CONN_STORE_SQL: &str = "c0a1b2c3-0301-4d5e-8f90-a1b2c3d4e501";
const CONN_SUPPLIER_API: &str = "c0a1b2c3-0302-4d5e-8f90-a1b2c3d4e502";
const CONN_FINANCE_SQL: &str = "c0a1b2c3-0303-4d5e-8f90-a1b2c3d4e503";
const CONN_CLOUD_GATEWAY: &str = "c0a1b2c3-03ff-4d5e-8f90-a1b2c3d4e5ff";
const GW_HQ: &str = "6a7b8c9d-0401-4e2f-9a3b-4c5d6e7f8a01";
const GW_VNET: &str = "6a7b8c9d-0402-4e2f-9a3b-4c5d6e7f8a02";
const GW_PERSONAL: &str = "6a7b8c9d-0403-4e2f-9a3b-4c5d6e7f8a03";

// Principals.
const DANA: &str = "7d1e2f30-0501-4a6b-8c7d-9e0f1a2b3c01";
const RAVI: &str = "7d1e2f30-0502-4a6b-8c7d-9e0f1a2b3c02";
const ENGINEERS: &str = "7d1e2f30-0503-4a6b-8c7d-9e0f1a2b3c03";
const ANALYSTS: &str = "7d1e2f30-0504-4a6b-8c7d-9e0f1a2b3c04";
const PROD_OPS: &str = "7d1e2f30-0505-4a6b-8c7d-9e0f1a2b3c05";
const CI_DEPLOY: &str = "7d1e2f30-0506-4a6b-8c7d-9e0f1a2b3c06";
const CI_DEPLOY_APP: &str = "7d1e2f30-0507-4a6b-8c7d-9e0f1a2b3c07";
const REGIONAL_MANAGERS: &str = "7d1e2f30-0508-4a6b-8c7d-9e0f1a2b3c08";
const TENANT: &str = "7d1e2f30-0509-4a6b-8c7d-9e0f1a2b3c09";

fn key(ws: &str, id: &str) -> ResourceKey {
    ResourceKey {
        workspace_id: ws.to_string(),
        item_id: id.to_string(),
    }
}

fn user(id: &str, name: &str, upn: &str) -> Principal {
    Principal {
        id: id.to_string(),
        display_name: Some(name.to_string()),
        principal_type: PrincipalType::User,
        user_principal_name: Some(upn.to_string()),
        app_id: None,
        group_type: None,
    }
}

fn group(id: &str, name: &str) -> Principal {
    Principal {
        id: id.to_string(),
        display_name: Some(name.to_string()),
        principal_type: PrincipalType::Group,
        user_principal_name: None,
        app_id: None,
        group_type: Some("SecurityGroup".to_string()),
    }
}

fn ci_deploy() -> Principal {
    Principal {
        id: CI_DEPLOY.to_string(),
        display_name: Some("larkspur-ci-deploy".to_string()),
        principal_type: PrincipalType::ServicePrincipal,
        user_principal_name: None,
        app_id: Some(CI_DEPLOY_APP.to_string()),
        group_type: None,
    }
}

fn assign(principal: Principal, role: WorkspaceRole) -> RoleAssignment {
    RoleAssignment { principal, role }
}

fn ready<T>(value: T) -> Fetched<T> {
    Fetched::Ready {
        value,
        complete: true,
    }
}

fn forbidden(request_id: &str, message: &str) -> AccessFailure {
    AccessFailure {
        kind: ListingFailure::NoAccess,
        code: Some("HTTP 403".to_string()),
        request_id: Some(request_id.to_string()),
        message: format!("Forbidden: {message} (request id {request_id})"),
    }
}

fn ravi() -> Principal {
    user(RAVI, "Ravi Menon", "ravi@larkspur.example")
}

/// The sample's item shares with the Admin APIs switch on: what
/// `sample_access(now, true)` holds in `shares`, without building the rest
/// of the report. Three of the inventory's items were read, one refused.
pub fn sample_shares() -> AdminShares {
    AdminShares::Read {
        items: vec![
            ItemShares {
                item: key(WS_DEV, DEV_REPORT),
                item_name: "Daily Revenue".to_string(),
                item_type: ItemType::Report,
                shares: ready(vec![
                    ItemShare {
                        principal: group(REGIONAL_MANAGERS, "Regional Managers"),
                        permissions: vec!["Read".to_string()],
                        additional_permissions: Vec::new(),
                    },
                    ItemShare {
                        principal: ravi(),
                        permissions: vec!["Read".to_string(), "Reshare".to_string()],
                        additional_permissions: Vec::new(),
                    },
                ]),
            },
            ItemShares {
                item: key(WS_DEV, DEV_SALES),
                item_name: "Sales".to_string(),
                item_type: ItemType::SemanticModel,
                shares: ready(vec![ItemShare {
                    principal: group(REGIONAL_MANAGERS, "Regional Managers"),
                    permissions: vec!["Read".to_string(), "Explore".to_string()],
                    additional_permissions: Vec::new(),
                }]),
            },
            ItemShares {
                item: key(WS_PROD, PROD_SALES),
                item_name: "Sales".to_string(),
                item_type: ItemType::SemanticModel,
                shares: Fetched::Failed(forbidden(
                    "sample-request-0403-admin",
                    "The admin API refused this item.",
                )),
            },
        ],
        total_items: crate::sample::sample_items().len(),
    }
}

/// The sample's access report. `admin` is the Admin APIs switch.
pub fn sample_access(now: DateTime<Utc>, admin: bool) -> AccessReport {
    let dana = || user(DANA, "Dana Whitfield", "dana@larkspur.example");
    let engineers = || group(ENGINEERS, "Larkspur Data Engineers");
    let analysts = || group(ANALYSTS, "Larkspur Analysts");
    let workspaces = vec![
        WorkspaceAccess {
            workspace_id: WS_DEV.to_string(),
            workspace_name: "Larkspur Sales [Dev]".to_string(),
            roles: ready(vec![
                assign(dana(), WorkspaceRole::Admin),
                assign(engineers(), WorkspaceRole::Member),
                assign(ci_deploy(), WorkspaceRole::Contributor),
                assign(analysts(), WorkspaceRole::Viewer),
            ]),
        },
        WorkspaceAccess {
            workspace_id: WS_PROD.to_string(),
            workspace_name: "Larkspur Sales [Prod]".to_string(),
            roles: ready(vec![
                assign(group(PROD_OPS, "Larkspur Prod Ops"), WorkspaceRole::Admin),
                assign(dana(), WorkspaceRole::Member),
                assign(ci_deploy(), WorkspaceRole::Contributor),
                assign(analysts(), WorkspaceRole::Viewer),
                assign(ravi(), WorkspaceRole::Viewer),
                assign(
                    Principal {
                        id: TENANT.to_string(),
                        display_name: None,
                        principal_type: PrincipalType::EntireTenant,
                        user_principal_name: None,
                        app_id: None,
                        group_type: None,
                    },
                    WorkspaceRole::Viewer,
                ),
            ]),
        },
        // The sample identity is a Contributor here: listing role
        // assignments needs Member or higher.
        WorkspaceAccess {
            workspace_id: WS_RT.to_string(),
            workspace_name: "Larkspur Realtime".to_string(),
            roles: Fetched::Failed(forbidden(
                "sample-request-0403-roles",
                "InsufficientWorkspaceRole: listing role assignments needs the Member role or higher.",
            )),
        },
        WorkspaceAccess {
            workspace_id: WS_FINANCE.to_string(),
            workspace_name: "Larkspur Finance".to_string(),
            roles: Fetched::Failed(forbidden(
                "sample-request-0403-finance",
                "InsufficientPrivileges: the signed-in identity is not a member of this workspace.",
            )),
        },
    ];

    let onelake = vec![
        LakehouseRoles {
            item: key(WS_DEV, DEV_BRONZE),
            item_name: "BronzeLakehouse".to_string(),
            roles: ready(Vec::new()),
        },
        LakehouseRoles {
            item: key(WS_DEV, DEV_SILVER),
            item_name: "SilverLakehouse".to_string(),
            roles: ready(Vec::new()),
        },
        LakehouseRoles {
            item: key(WS_DEV, DEV_GOLD),
            item_name: "GoldLakehouse".to_string(),
            roles: ready(vec![
                DataAccessRole {
                    name: "DefaultReader".to_string(),
                    id: None,
                    paths: vec!["*".to_string()],
                    actions: vec!["Read".to_string()],
                    constrained: false,
                    entra_members: Vec::new(),
                    item_members: vec![ItemMember {
                        source_path: format!("{WS_DEV}/{DEV_GOLD}"),
                        item_access: vec!["ReadAll".to_string()],
                    }],
                },
                DataAccessRole {
                    name: "RegionalSales".to_string(),
                    id: Some("8e9f0a1b-0601-4c2d-9e3f-4a5b6c7d8e01".to_string()),
                    paths: vec![
                        "Tables/orders".to_string(),
                        "Tables/daily_revenue".to_string(),
                    ],
                    actions: vec!["Read".to_string()],
                    constrained: true,
                    entra_members: vec![ANALYSTS.to_string(), REGIONAL_MANAGERS.to_string()],
                    item_members: Vec::new(),
                },
            ]),
        },
        LakehouseRoles {
            item: key(WS_PROD, PROD_GOLD),
            item_name: "GoldLakehouse".to_string(),
            roles: Fetched::Failed(AccessFailure {
                kind: ListingFailure::Other,
                code: Some("HTTP 400 DataAccessRolesNotEnabled".to_string()),
                request_id: Some("sample-request-0400-onelake".to_string()),
                message: "OneLake data access roles are not enabled on this lakehouse.".to_string(),
            }),
        },
    ];

    let shares = if admin {
        sample_shares()
    } else {
        AdminShares::Off
    };

    AccessReport {
        workspaces,
        onelake,
        // Every lakehouse in the sample inventory, the Test stage included.
        lakehouses_total: crate::sample::sample_items()
            .iter()
            .filter(|i| i.item_type == ItemType::Lakehouse)
            .count(),
        shares,
        source: FactSource::SampleData,
        observed_at: now,
    }
}

fn connection(
    id: &str,
    name: &str,
    connectivity: &str,
    gateway: &str,
    (kind, path): (&str, &str),
    credential: &str,
    privacy: &str,
) -> Connection {
    Connection {
        id: id.to_string(),
        display_name: Some(name.to_string()),
        connectivity: connectivity.to_string(),
        gateway_id: Some(gateway.to_string()),
        connection_type: Some(kind.to_string()),
        path: Some(path.to_string()),
        credential_type: Some(credential.to_string()),
        privacy_level: Some(privacy.to_string()),
        my_role: Some("Owner".to_string()),
    }
}

/// The sample's connections and gateways.
pub fn sample_connections(now: DateTime<Utc>) -> ConnectionsReport {
    let connections = vec![
        connection(
            CONN_STORE_SQL,
            "Larkspur store orders (SQL Server)",
            "OnPremisesGateway",
            GW_HQ,
            ("SQL", "store-sql01.larkspur.example;StoreOrders"),
            "Windows",
            "Organizational",
        ),
        connection(
            CONN_SUPPLIER_API,
            "Supplier catalog API",
            "ShareableCloud",
            CONN_CLOUD_GATEWAY,
            ("Web", "https://api.supplier.example/catalog"),
            "OAuth2",
            "Public",
        ),
        connection(
            CONN_FINANCE_SQL,
            "Finance ledger (Azure SQL)",
            "VirtualNetworkGateway",
            GW_VNET,
            ("SQL", "larkspur-finance.database.example;Ledger"),
            "ServicePrincipal",
            "Private",
        ),
    ];
    let gateways = vec![
        Gateway {
            id: GW_HQ.to_string(),
            display_name: Some("Larkspur HQ gateway".to_string()),
            gateway_type: "OnPremises".to_string(),
            version: Some("3000.250.5".to_string()),
            member_count: Some(2),
            capacity_id: None,
            virtual_network: None,
        },
        Gateway {
            id: GW_VNET.to_string(),
            display_name: Some("larkspur-vnet-gateway".to_string()),
            gateway_type: "VirtualNetwork".to_string(),
            version: None,
            member_count: Some(1),
            capacity_id: Some(CAPACITY.to_string()),
            virtual_network: Some("rg-larkspur-data / vnet-larkspur / snet-fabric".to_string()),
        },
        Gateway {
            id: GW_PERSONAL.to_string(),
            display_name: None,
            gateway_type: "OnPremisesPersonal".to_string(),
            version: Some("3000.250.5".to_string()),
            member_count: None,
            capacity_id: None,
            virtual_network: None,
        },
    ];
    ConnectionsReport {
        connections: ready(connections),
        gateways: ready(gateways),
        source: FactSource::SampleData,
        observed_at: now,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::{MatrixCell, access_matrix};
    use crate::connections::{ConnectivityGroup, connection_usage};
    use chrono::TimeZone;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 10, 9, 0, 0).unwrap()
    }

    #[test]
    fn sample_keys_exist_in_the_sample_inventory() {
        let tenant = crate::sample::sample_tenant(now());
        let inv = &tenant.inventory;
        let access = sample_access(now(), true);
        for w in &access.workspaces {
            assert!(
                inv.workspace(&w.workspace_id).is_some()
                    || inv.failed_workspaces.iter().any(|f| f.id == w.workspace_id),
                "{}",
                w.workspace_name
            );
        }
        for lh in &access.onelake {
            assert_eq!(inv.item(&lh.item).unwrap().item_type, ItemType::Lakehouse);
        }
        assert_eq!(
            access.lakehouses_total,
            inv.items
                .iter()
                .filter(|i| i.item_type == ItemType::Lakehouse)
                .count()
        );
        if let AdminShares::Read { items, total_items } = &access.shares {
            assert_eq!(*total_items, inv.items.len());
            for i in items {
                assert_eq!(inv.item(&i.item).unwrap().item_type, i.item_type);
            }
        } else {
            panic!("admin sample reads shares");
        }
    }

    #[test]
    fn sample_shares_are_the_admin_reports_shares_and_counts_follow_the_inventory() {
        let inv = crate::sample::sample_inventory(now());
        let shares = sample_shares();
        assert_eq!(shares, sample_access(now(), true).shares);
        assert_eq!(sample_access(now(), false).shares, AdminShares::Off);
        match &shares {
            AdminShares::Read { items, total_items } => {
                assert_eq!(*total_items, inv.items.len());
                assert!(
                    items.len() < *total_items,
                    "the sample shows a share budget"
                );
                assert!(items.iter().any(|i| i.shares.failure().is_some()));
            }
            other => panic!("{other:?}"),
        }
        assert!(shares.is_partial());
        let access = sample_access(now(), false);
        assert!(access.onelake.len() < access.lakehouses_total);
        assert!(access.is_partial());
    }

    #[test]
    fn sample_exercises_every_access_state() {
        let access = sample_access(now(), false);
        assert_eq!(access.shares, AdminShares::Off);
        let types: Vec<_> = access
            .workspaces
            .iter()
            .filter_map(|w| w.roles.ready())
            .flatten()
            .map(|a| a.principal.principal_type.clone())
            .collect();
        for t in [
            PrincipalType::User,
            PrincipalType::Group,
            PrincipalType::ServicePrincipal,
            PrincipalType::EntireTenant,
        ] {
            assert!(types.contains(&t), "{t:?}");
        }
        let refused: Vec<_> = access.refused().collect();
        assert!(
            refused
                .iter()
                .any(|(_, f)| f.code.as_deref() == Some("HTTP 403") && f.request_id.is_some())
        );
        let m = access_matrix(&access, "");
        assert!(
            m.rows
                .iter()
                .all(|r| r.cells[2] == MatrixCell::NoPermission)
        );
        assert!(access.onelake.iter().any(|l| {
            l.roles
                .ready()
                .is_some_and(|r| r.iter().any(|r| !r.entra_members.is_empty()))
        }));
        assert!(access.onelake.iter().any(|l| l.roles.failure().is_some()));
    }

    #[test]
    fn one_gateway_connection_is_used_by_the_sample_pipeline() {
        let tenant = crate::sample::sample_tenant(now());
        let report = sample_connections(now());
        let conns = report.connections.ready().unwrap();
        let groups: Vec<_> = conns.iter().map(|c| c.connectivity_group()).collect();
        assert!(groups.contains(&ConnectivityGroup::Cloud));
        assert!(groups.contains(&ConnectivityGroup::OnPremisesGateway));
        assert!(groups.contains(&ConnectivityGroup::VirtualNetwork));
        let decoded: Vec<_> = tenant
            .definitions
            .iter()
            .map(|(k, raw)| {
                (
                    k.clone(),
                    crate::definition::decode_definition(raw, 1 << 20),
                )
            })
            .collect();
        let defs: Vec<_> = decoded.iter().map(|(k, d)| (k.clone(), d)).collect();
        let uses = connection_usage(conns, &defs);
        assert_eq!(uses.len(), 1);
        assert_eq!(uses[0].connection_id, CONN_STORE_SQL);
        let pipeline = tenant.inventory.item(&uses[0].item).unwrap();
        assert_eq!(pipeline.display_name, "SilverIngest");
        assert!(
            report.gateway(GW_HQ).is_some()
                && report.gateway(GW_PERSONAL).unwrap().member_count.is_none()
        );
    }
}
