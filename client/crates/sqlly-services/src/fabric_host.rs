//! Tells a Fabric warehouse or SQL analytics endpoint from other SQL Server
//! connections by its host name.

use sqlly_core::{ConnectionKind, ConnectionProfile};

/// Whether `server` is the host of a Fabric warehouse or SQL analytics
/// endpoint. A SQL database in Fabric has another host and is a full SQL
/// engine, so it is not one.
pub fn is_warehouse_host(server: &str) -> bool {
    let server = server.trim().to_ascii_lowercase();
    let server = server.strip_prefix("tcp:").unwrap_or(&server);
    let host = server
        .split([',', ':'])
        .next()
        .unwrap_or_default()
        .trim()
        .trim_end_matches('.');
    host.ends_with(".datawarehouse.fabric.microsoft.com")
        || host.ends_with(".datawarehouse.pbidedicated.windows.net")
        || host.ends_with(".sql.fabric.microsoft.com")
}

pub fn is_warehouse(profile: &ConnectionProfile) -> bool {
    profile.database_type.connection_kind() == ConnectionKind::Tds
        && is_warehouse_host(&profile.server)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_warehouse_hosts_count() {
        for host in [
            "abc.datawarehouse.fabric.microsoft.com",
            "tcp:ABC.datawarehouse.fabric.microsoft.com,1433",
            "abc.datawarehouse.pbidedicated.windows.net.",
        ] {
            assert!(is_warehouse_host(host), "{host}");
        }
        for host in [
            "abc.database.fabric.microsoft.com",
            "abc.database.windows.net",
            "datawarehouse.fabric.microsoft.com.evil.com",
            "",
        ] {
            assert!(!is_warehouse_host(host), "{host}");
        }
    }
}
