//! The services a Fabric tool talks to, each with its own host and token
//! audience. A token for one plane is refused by the others, so a client is
//! always built for a plane and a token is always asked for with its scope.

use crate::rest::{FABRIC_API_BASE, FABRIC_SCOPE};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Plane {
    /// Fabric REST.
    Fabric,
    /// Power BI REST: refreshes, admin and Execute Queries.
    PowerBi,
    /// Azure Resource Manager: capacity resources, pause and resume.
    Arm,
    /// OneLake over the ADLS Gen2 API.
    OneLake,
    /// Azure Monitor Logs query API.
    LogAnalytics,
}

impl Plane {
    pub const ALL: [Plane; 5] = [
        Plane::Fabric,
        Plane::PowerBi,
        Plane::Arm,
        Plane::OneLake,
        Plane::LogAnalytics,
    ];

    /// Entra scope for tokens of this plane.
    pub fn scope(self) -> &'static str {
        match self {
            Plane::Fabric => FABRIC_SCOPE,
            Plane::PowerBi => "https://analysis.windows.net/powerbi/api/.default",
            Plane::Arm => "https://management.azure.com/.default",
            Plane::OneLake => "https://storage.azure.com/.default",
            Plane::LogAnalytics => "https://api.loganalytics.io/.default",
        }
    }

    /// Where this plane's requests go. A client never sends its token to
    /// another host.
    pub fn base_url(self) -> &'static str {
        match self {
            Plane::Fabric => FABRIC_API_BASE,
            Plane::PowerBi => "https://api.powerbi.com/v1.0/myorg",
            Plane::Arm => "https://management.azure.com",
            Plane::OneLake => "https://onelake.dfs.fabric.microsoft.com",
            Plane::LogAnalytics => "https://api.loganalytics.io/v1",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn every_plane_has_its_own_host_and_scope() {
        let scopes: BTreeSet<_> = Plane::ALL.iter().map(|p| p.scope()).collect();
        let hosts: BTreeSet<_> = Plane::ALL.iter().map(|p| p.base_url()).collect();
        assert_eq!(scopes.len(), Plane::ALL.len());
        assert_eq!(hosts.len(), Plane::ALL.len());
        assert!(hosts.iter().all(|h| h.starts_with("https://")));
    }
}
