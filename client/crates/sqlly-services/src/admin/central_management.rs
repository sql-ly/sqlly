//! Servers registered on a Central Management Server.
//!
//! Any SQL Server can be one: the list lives in its `msdb`, in shared views
//! that members of `ServerGroupReaderRole` may read.

use std::collections::HashMap;

/// Groups first, then servers. Only Database Engine registrations; the
/// tables also hold Analysis Services and Reporting Services.
pub const GROUPS_SQL: &str = "SELECT server_group_id, parent_id, name, is_system_object \
     FROM msdb.dbo.sysmanagement_shared_server_groups WHERE server_type = 0;";
pub const SERVERS_SQL: &str = "SELECT server_group_id, name, server_name, description \
     FROM msdb.dbo.sysmanagement_shared_registered_servers WHERE server_type = 0 \
     ORDER BY name;";

/// Deepest nesting followed; a longer chain is a loop in the data.
const MAX_DEPTH: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupRow {
    pub id: i64,
    pub parent: Option<i64>,
    pub name: String,
    /// The hidden root every group hangs from.
    pub system: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerRow {
    pub group: i64,
    pub name: String,
    pub address: String,
    pub description: String,
}

/// One registered server, ready to list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CentralServer {
    /// Groups from the top down; empty for a server outside any group.
    pub group_path: Vec<String>,
    pub name: String,
    /// What to connect to: `host`, `host\instance` or `host,port`.
    pub address: String,
    pub description: String,
}

/// Put each server under its group's path, sorted by path and then name.
pub fn registered_servers(groups: &[GroupRow], servers: Vec<ServerRow>) -> Vec<CentralServer> {
    let by_id: HashMap<i64, &GroupRow> = groups.iter().map(|group| (group.id, group)).collect();
    let path = |mut id: i64| {
        let mut path = Vec::new();
        for _ in 0..MAX_DEPTH {
            let Some(group) = by_id.get(&id) else { break };
            if !group.system {
                path.push(group.name.clone());
            }
            match group.parent {
                Some(parent) if parent != id => id = parent,
                _ => break,
            }
        }
        path.reverse();
        path
    };
    let mut list: Vec<CentralServer> = servers
        .into_iter()
        .filter(|server| !server.address.trim().is_empty())
        .map(|server| CentralServer {
            group_path: path(server.group),
            name: if server.name.trim().is_empty() {
                server.address.trim().to_string()
            } else {
                server.name.trim().to_string()
            },
            address: server.address.trim().to_string(),
            description: server.description,
        })
        .collect();
    list.sort_by_cached_key(|server| {
        (
            server
                .group_path
                .iter()
                .map(|name| name.to_lowercase())
                .collect::<Vec<_>>(),
            server.name.to_lowercase(),
        )
    });
    list
}

/// Host and port of a registered address. `tcp:` is dropped; a named
/// instance stays with the host, which is how SQLly looks its port up.
pub fn host_and_port(address: &str) -> (String, Option<u16>) {
    let address = address.trim();
    let address = match address.get(..4) {
        Some(prefix) if prefix.eq_ignore_ascii_case("tcp:") => &address[4..],
        _ => address,
    };
    match address.rsplit_once(',') {
        Some((host, port)) => match port.trim().parse::<u16>() {
            Ok(port) if port > 0 => (host.trim().to_string(), Some(port)),
            _ => (address.to_string(), None),
        },
        None => (address.to_string(), None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group(id: i64, parent: Option<i64>, name: &str, system: bool) -> GroupRow {
        GroupRow {
            id,
            parent,
            name: name.into(),
            system,
        }
    }

    fn server(group: i64, name: &str, address: &str) -> ServerRow {
        ServerRow {
            group,
            name: name.into(),
            address: address.into(),
            description: String::new(),
        }
    }

    #[test]
    fn servers_carry_their_whole_path_and_not_the_system_root() {
        let groups = [
            group(1, None, "DatabaseEngineServerGroup", true),
            group(6, Some(1), "Client A", false),
            group(7, Some(6), "Prod", false),
        ];
        let list = registered_servers(
            &groups,
            vec![
                server(7, "orders", "a-sql1,1444"),
                server(1, "tools", "tools"),
                server(6, "", "a-dev\\two"),
                server(7, "blank", " "),
            ],
        );
        let shown: Vec<(String, &str)> = list
            .iter()
            .map(|s| (s.group_path.join(" / "), s.name.as_str()))
            .collect();
        assert_eq!(
            shown,
            [
                (String::new(), "tools"),
                ("Client A".into(), "a-dev\\two"),
                ("Client A / Prod".into(), "orders"),
            ]
        );
    }

    #[test]
    fn a_loop_or_a_missing_group_still_lists_the_server() {
        let groups = [group(2, Some(3), "x", false), group(3, Some(2), "y", false)];
        let list = registered_servers(&groups, vec![server(2, "a", "a"), server(9, "b", "b")]);
        assert_eq!(list.len(), 2);
        assert!(list[0].group_path.is_empty());
    }

    #[test]
    fn addresses_split_into_host_and_port() {
        for (address, host, port) in [
            ("sql1", "sql1", None),
            ("tcp:sql1.example.com, 1444", "sql1.example.com", Some(1444)),
            ("sql1\\dev", "sql1\\dev", None),
            ("sql1,abc", "sql1,abc", None),
        ] {
            assert_eq!(host_and_port(address), (host.to_string(), port));
        }
    }
}
