//! Turns Windows and Entra groups into people.
//!
//! SQL Server can ask Active Directory through `xp_logininfo`, with real limits: it reads global
//! groups only, needs a reachable domain controller and a privileged caller, and answers with an
//! empty result (not an error) for a valid group that is not itself a login. Entra group members
//! are not visible from T-SQL at all. Every one of those cases stays "not read"; none is reported
//! as an empty group. What it does list is only "unverified", since it skips universal and nested
//! groups it cannot resolve without saying so. A membership file exported from the directory fills the gaps.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use sqlly_core::ConnectionProfile;

use super::model::{GroupExpansion, GroupMember, GroupSource, GroupStatus, MemberKind};
use super::notice::Notice;
use crate::query::QueryExecutor;
use crate::security_simulator::CancelToken;
use crate::security_simulator::adapters::{cell_str, quote_tsql_nvarchar, run_discovery_query};

/// Groups followed below one top-level group before giving up on the rest.
const MAX_NESTED_GROUPS: usize = 500;

/// Membership supplied by the user, keyed by lower-cased group name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportedGroups {
    groups: BTreeMap<String, ImportedGroup>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ImportedGroup {
    name: String,
    /// `None` where the file does not say what the member is.
    members: Vec<(String, Option<MemberKind>)>,
}

impl ImportedGroups {
    pub fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }

    pub fn len(&self) -> usize {
        self.groups.len()
    }

    pub fn contains(&self, group: &str) -> bool {
        self.groups.contains_key(&group.trim().to_lowercase())
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.groups.values().map(|g| g.name.as_str())
    }

    /// Follows nested groups inside the file. A nested group the file does not describe makes the
    /// result partial, and so does a member that may be such a group.
    pub(super) fn expand(&self, server: &str, group: &str) -> Option<GroupExpansion> {
        if !self.contains(group) {
            return None;
        }
        let mut walk = Walk::new(group);
        let mut untyped = BTreeSet::new();
        while let Some((name, path)) = walk.next() {
            match self.groups.get(&name.to_lowercase()) {
                Some(entry) => {
                    for (member, kind) in &entry.members {
                        // Having members makes it a group, whatever its row says.
                        let kind = if self.contains(member) {
                            MemberKind::Group
                        } else {
                            if kind.is_none() {
                                untyped.insert(member.to_lowercase());
                            }
                            kind.unwrap_or(MemberKind::Person)
                        };
                        walk.add(member, kind, &path);
                    }
                }
                None => walk.note(Notice::NestedGroupNotInFile { name }),
            }
        }
        if !untyped.is_empty() {
            walk.note(Notice::MembersWithoutType {
                count: untyped.len().to_string(),
            });
        }
        Some(walk.finish(server, GroupSource::ImportedFile))
    }
}

/// Parses `group,member,member_type`. A row with an empty member states that the group is empty,
/// and a member without a type may be a group.
pub fn parse_group_file(text: &str) -> Result<ImportedGroups, String> {
    let mut reader = csv::ReaderBuilder::new()
        .flexible(true)
        .trim(csv::Trim::All)
        .from_reader(text.trim_start_matches('\u{feff}').as_bytes());
    let headers = reader
        .headers()
        .map_err(|e| format!("cannot read the header row: {e}"))?
        .clone();
    let column = |names: &[&str]| {
        headers
            .iter()
            .position(|h| names.iter().any(|n| h.eq_ignore_ascii_case(n)))
    };
    let (Some(group_col), Some(member_col)) = (column(&["group"]), column(&["member"])) else {
        return Err("the file needs a header row with the columns group and member".to_string());
    };
    let kind_col = column(&["member_type", "type", "objectclass"]);

    let mut out = ImportedGroups::default();
    for (n, record) in reader.records().enumerate() {
        let line = n + 2;
        let record = record.map_err(|e| format!("line {line}: {e}"))?;
        let group = record.get(group_col).unwrap_or("");
        let member = record.get(member_col).unwrap_or("");
        if group.is_empty() {
            if member.is_empty() {
                continue;
            }
            return Err(format!("line {line}: the group is missing"));
        }
        let kind = match kind_col
            .and_then(|c| record.get(c))
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str()
        {
            "" => None,
            "user" | "person" | "computer" | "serviceprincipal" | "service" => {
                Some(MemberKind::Person)
            }
            "group" => Some(MemberKind::Group),
            other => {
                return Err(format!(
                    "line {line}: member_type must be user or group, not {other}"
                ));
            }
        };
        let entry = out.groups.entry(group.to_lowercase()).or_default();
        if entry.name.is_empty() {
            entry.name = group.to_string();
        }
        if !member.is_empty() {
            entry.members.push((member.to_string(), kind));
        }
    }
    if out.is_empty() {
        return Err("the file lists no groups".to_string());
    }
    Ok(out)
}

/// Breadth-first walk over nested groups; each group and person is visited once, so cycles end.
struct Walk {
    root: String,
    queue: VecDeque<(String, Vec<String>)>,
    seen_groups: BTreeSet<String>,
    seen_people: BTreeSet<String>,
    members: Vec<GroupMember>,
    notes: Vec<Notice>,
    unread: usize,
}

impl Walk {
    fn new(root: &str) -> Self {
        Self {
            root: root.to_string(),
            queue: VecDeque::from([(root.to_string(), vec![root.to_string()])]),
            seen_groups: BTreeSet::from([root.to_lowercase()]),
            seen_people: BTreeSet::new(),
            members: Vec::new(),
            notes: Vec::new(),
            unread: 0,
        }
    }

    fn next(&mut self) -> Option<(String, Vec<String>)> {
        if self.seen_groups.len() > MAX_NESTED_GROUPS && !self.queue.is_empty() {
            self.queue.clear();
            self.note(Notice::NestedGroupLimit {
                limit: MAX_NESTED_GROUPS,
            });
        }
        self.queue.pop_front()
    }

    fn add(&mut self, name: &str, kind: MemberKind, path: &[String]) {
        let seen = match kind {
            MemberKind::Person => &mut self.seen_people,
            MemberKind::Group => &mut self.seen_groups,
        };
        if !seen.insert(name.to_lowercase()) {
            return;
        }
        self.members.push(GroupMember {
            name: name.to_string(),
            kind,
            path: path.to_vec(),
        });
        if kind == MemberKind::Group {
            let mut path = path.to_vec();
            path.push(name.to_string());
            self.queue.push_back((name.to_string(), path));
        }
    }

    /// Something could not be read, so the result is not the whole group.
    fn note(&mut self, notice: Notice) {
        self.unread += 1;
        self.notes.push(notice);
    }

    fn finish(mut self, server: &str, source: GroupSource) -> GroupExpansion {
        self.members.sort();
        let status = match (self.unread, self.members.is_empty()) {
            (0, _) => GroupStatus::Expanded,
            (_, false) => GroupStatus::Partial,
            (_, true) => GroupStatus::NotExpanded,
        };
        GroupExpansion {
            server: server.to_string(),
            group: self.root,
            status,
            source: if status == GroupStatus::NotExpanded {
                GroupSource::Unread
            } else {
                source
            },
            notes: self.notes,
            members: self.members,
        }
    }
}

pub(super) fn not_expanded(server: &str, group: &str, reason: Notice) -> GroupExpansion {
    GroupExpansion {
        server: server.to_string(),
        group: group.to_string(),
        status: GroupStatus::NotExpanded,
        source: GroupSource::Unread,
        notes: vec![reason],
        members: Vec::new(),
    }
}

/// Asks SQL Server for a Windows group's members, following nested groups it returns.
pub(super) async fn expand_windows_group(
    executor: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    server: &str,
    group: &str,
    cancel: &CancelToken,
) -> GroupExpansion {
    let mut walk = Walk::new(group);
    while let Some((name, path)) = walk.next() {
        if cancel.is_cancelled() {
            walk.note(Notice::GroupReadCancelled);
            break;
        }
        let Ok(literal) = quote_tsql_nvarchar(&name) else {
            walk.note(Notice::GroupNameInvalid { name });
            continue;
        };
        let sql =
            format!("EXEC master.sys.xp_logininfo @acctname = {literal}, @option = 'members'");
        match run_discovery_query(executor, profile, &sql, cancel).await {
            Ok(result) if result.rows.is_empty() => walk.note(Notice::GroupNoAnswer { name }),
            Ok(result) => {
                for row in &result.rows {
                    let Some(member) = cell_str(row, 0) else {
                        walk.note(Notice::GroupMemberUnnamed { name: name.clone() });
                        continue;
                    };
                    let kind = match cell_str(row, 1).unwrap_or_default().trim() {
                        t if t.eq_ignore_ascii_case("group") => MemberKind::Group,
                        _ => MemberKind::Person,
                    };
                    walk.add(member.trim(), kind, &path);
                }
            }
            Err(e) => walk.note(Notice::GroupUnread {
                name,
                error: Notice::cause(&e),
            }),
        }
    }
    let mut out = walk.finish(server, GroupSource::Server);
    if out.source == GroupSource::Server {
        out.notes.push(Notice::NestedGroupsCaveat);
        // No error is not proof: xp_logininfo skips groups it cannot resolve without a word.
        if out.status == GroupStatus::Expanded {
            out.status = GroupStatus::Unverified;
        }
    }
    out
}
