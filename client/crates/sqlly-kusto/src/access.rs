//! Security roles: who holds which one, and the scripts that change that
//! without locking the person running them out.

use serde_json::Value;

use crate::RawTable;
use crate::policies::script::{assemble, literal, name};
use crate::policies::{ScriptWords, WayBack, field};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Role {
    Admins,
    Users,
    Viewers,
    UnrestrictedViewers,
    Ingestors,
    Monitors,
}

impl Role {
    pub const ALL: [Self; 6] = [
        Self::Admins,
        Self::Users,
        Self::Viewers,
        Self::UnrestrictedViewers,
        Self::Ingestors,
        Self::Monitors,
    ];

    /// The word the commands use. Stable, never translated.
    pub fn keyword(self) -> &'static str {
        match self {
            Self::Admins => "admins",
            Self::Users => "users",
            Self::Viewers => "viewers",
            Self::UnrestrictedViewers => "unrestrictedviewers",
            Self::Ingestors => "ingestors",
            Self::Monitors => "monitors",
        }
    }

    /// The role at the end of `Table T Admin` or `AllDatabasesAdmin`.
    fn from_shown(role: &str) -> Option<Self> {
        let role: String = role
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
            .to_ascii_lowercase();
        let role = role.strip_suffix('s').unwrap_or(&role);
        [
            // Before `viewer`, which it ends with.
            Self::UnrestrictedViewers,
            Self::Admins,
            Self::Users,
            Self::Viewers,
            Self::Ingestors,
            Self::Monitors,
        ]
        .into_iter()
        .find(|known| role.ends_with(known.keyword().trim_end_matches('s')))
    }
}

/// Something that has security roles.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Target {
    Database(String),
    Table(String),
    ExternalTable(String),
    MaterializedView(String),
    Function(String),
    /// The principals a follower cluster adds to a followed database.
    Follower(String),
}

impl Target {
    pub fn roles(&self) -> &'static [Role] {
        match self {
            Self::Database(_) => &Role::ALL,
            Self::Table(_) => &[Role::Admins, Role::Ingestors],
            Self::ExternalTable(_) | Self::MaterializedView(_) | Self::Function(_) => {
                &[Role::Admins]
            }
            Self::Follower(_) => &[Role::Admins, Role::Users, Role::Viewers, Role::Monitors],
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Self::Database(n)
            | Self::Table(n)
            | Self::ExternalTable(n)
            | Self::MaterializedView(n)
            | Self::Function(n)
            | Self::Follower(n) => n,
        }
    }

    fn reference(&self) -> String {
        let kind = match self {
            Self::Database(_) => "database",
            Self::Table(_) => "table",
            Self::ExternalTable(_) => "external table",
            Self::MaterializedView(_) => "materialized-view",
            Self::Function(_) => "function",
            Self::Follower(_) => "follower database",
        };
        format!("{kind} {}", name(self.name()))
    }

    pub fn show_command(&self) -> String {
        match self {
            Self::Follower(_) => format!(".show {}", self.reference()),
            _ => format!(".show {} principals", self.reference()),
        }
    }

    /// `.set` is not documented for a follower database.
    pub fn can_set(&self) -> bool {
        !matches!(self, Self::Follower(_))
    }
}

/// Where a role listed on a target was given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    Here,
    Database,
    /// Given in the Azure portal; no command changes it.
    Cluster,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Assignment {
    /// `None` when the role's name was not recognised.
    pub role: Option<Role>,
    /// The role as the cluster names it.
    pub role_text: String,
    pub origin: Origin,
    pub kind: String,
    pub display_name: String,
    pub object_id: String,
    /// What a command names the principal by. Some principals of other
    /// tenants come back without one.
    pub fqn: Option<String>,
    pub notes: String,
}

impl Assignment {
    /// The principal as a person knows it, or the best the cluster gave.
    fn who(&self) -> String {
        [
            self.display_name.as_str(),
            self.fqn.as_deref().unwrap_or_default(),
            self.object_id.as_str(),
            self.kind.as_str(),
        ]
        .into_iter()
        .find(|name| !name.trim().is_empty())
        .unwrap_or_default()
        .to_string()
    }
}

/// Who holds roles on a target, as far as the cluster said.
#[derive(Clone, Debug, PartialEq)]
pub enum Current {
    List(Vec<Assignment>),
    /// A follower's override list, kept as the text it came in.
    Override {
        raw: String,
        kind: String,
    },
}

/// The answer to [`Target::show_command`]. `None` when it was cut short or
/// lacks the columns, which is never the same as nobody having access.
pub fn parse_current(target: &Target, table: &RawTable) -> Option<Current> {
    if table.truncated {
        return None;
    }
    if let Target::Follower(_) = target {
        table.column(&["AuthorizedPrincipalsOverride"])?;
        if table.rows.len() != 1 {
            return None;
        }
        return Some(Current::Override {
            raw: table
                .text(0, &["AuthorizedPrincipalsOverride"])
                .unwrap_or_else(|| "null".to_string()),
            kind: table
                .text(0, &["AuthorizedPrincipalsModificationKind"])
                .unwrap_or_default(),
        });
    }
    table.column(&["Role"])?;
    table.column(&["PrincipalFQN"])?;
    let text = |row, column: &str| table.text(row, &[column]).unwrap_or_default();
    Some(Current::List(
        (0..table.rows.len())
            .map(|row| {
                let role_text = text(row, "Role");
                let lower = role_text.to_ascii_lowercase();
                let origin = if lower.starts_with("alldatabases") || lower.starts_with("cluster") {
                    Origin::Cluster
                } else if lower.starts_with("database ") && !matches!(target, Target::Database(_)) {
                    Origin::Database
                } else {
                    Origin::Here
                };
                Assignment {
                    role: Role::from_shown(&role_text),
                    origin,
                    kind: text(row, "PrincipalType"),
                    display_name: text(row, "PrincipalDisplayName"),
                    object_id: text(row, "PrincipalObjectId"),
                    fqn: table.text(row, &["PrincipalFQN"]),
                    notes: text(row, "Notes"),
                    role_text,
                }
            })
            .collect(),
    ))
}

/// The overridden principals of a follower, for display.
pub fn override_principals(raw: &str) -> Option<Vec<String>> {
    let json: Value = serde_json::from_str(raw).ok()?;
    if json.is_null() {
        return Some(Vec::new());
    }
    json.as_array()?
        .iter()
        .map(|item| {
            Some(
                field(field(item, "Principal")?, "FullyQualifiedName")?
                    .as_str()?
                    .to_string(),
            )
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrincipalType {
    User,
    MicrosoftAccount,
    Group,
    App,
    /// Named like an app, by its object or client ID.
    ManagedIdentity,
}

impl PrincipalType {
    pub const ALL: [Self; 5] = [
        Self::User,
        Self::Group,
        Self::App,
        Self::ManagedIdentity,
        Self::MicrosoftAccount,
    ];

    fn prefix(self) -> &'static str {
        match self {
            Self::User => "aaduser",
            Self::MicrosoftAccount => "msauser",
            Self::Group => "aadgroup",
            Self::App | Self::ManagedIdentity => "aadapp",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrincipalProblem {
    Empty,
    /// Spaces, quotes or separators where an ID or address belongs.
    BadCharacters,
    NeedsAddress,
    NeedsId,
    /// An ID says nothing without the tenant it belongs to.
    NeedsTenant,
}

/// The principal string a command takes.
pub fn principal(kind: PrincipalType, id: &str, tenant: &str) -> Result<String, PrincipalProblem> {
    let (id, tenant) = (id.trim(), tenant.trim());
    if id.is_empty() {
        return Err(PrincipalProblem::Empty);
    }
    let bad =
        |c: char| c.is_control() || matches!(c, ';' | ',' | '\'' | '"' | '=' | '\\' | '(' | ')');
    // A group can go by its display name, which may hold spaces.
    let spaced = id.contains(char::is_whitespace) && kind != PrincipalType::Group;
    if id.contains(bad) || spaced || tenant.contains(bad) || tenant.contains(char::is_whitespace) {
        return Err(PrincipalProblem::BadCharacters);
    }
    let is_id = uuid::Uuid::try_parse(id).is_ok();
    let is_address = id.contains('@');
    match kind {
        PrincipalType::MicrosoftAccount if !is_address => {
            return Err(PrincipalProblem::NeedsAddress);
        }
        PrincipalType::User if !is_address && !is_id => {
            return Err(PrincipalProblem::NeedsAddress);
        }
        PrincipalType::App | PrincipalType::ManagedIdentity if !is_id => {
            return Err(PrincipalProblem::NeedsId);
        }
        _ => {}
    }
    if tenant.is_empty() && !is_address {
        return Err(PrincipalProblem::NeedsTenant);
    }
    let prefix = kind.prefix();
    Ok(if tenant.is_empty() {
        format!("{prefix}={id}")
    } else {
        format!("{prefix}={id};{tenant}")
    })
}

/// The person signed in, from `print details=current_principal_details()`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Me {
    pub object_id: String,
    pub upn: String,
    pub fqn: String,
}

pub const ME_COMMAND: &str = "print details = current_principal_details()";

pub fn parse_me(table: &RawTable) -> Option<Me> {
    let details = table.json(0, &["details"])?;
    let text = |key| {
        field(&details, key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let me = Me {
        object_id: text("ObjectId"),
        upn: text("UserPrincipalName"),
        fqn: text("FQN"),
    };
    (!me.object_id.is_empty() || !me.fqn.is_empty()).then_some(me)
}

fn same_text(a: &str, b: &str) -> bool {
    !a.is_empty() && a.eq_ignore_ascii_case(b)
}

/// The part between `=` and `;`: an ID or an address.
fn identifier(principal: &str) -> &str {
    let rest = principal.split_once('=').map_or(principal, |(_, r)| r);
    rest.split(';').next().unwrap_or(rest).trim()
}

fn is_group(principal: &str) -> bool {
    principal.to_ascii_lowercase().starts_with("aadgroup=")
}

/// Whether `principal` names the holder of `assignment`. The same person
/// can be written by ID or by address, and the list shows only one as the
/// name and often the other beside it.
fn names(principal: &str, assignment: &Assignment) -> bool {
    let id = identifier(principal);
    assignment
        .fqn
        .as_deref()
        .is_some_and(|fqn| same_text(fqn, principal) || same_text(identifier(fqn), id))
        || same_text(&assignment.object_id, id)
        || (id.contains('@')
            && assignment
                .display_name
                .split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | ':' | ',' | ';'))
                .any(|word| same_text(word, id)))
}

fn is_me(principal: &str, me: &Me) -> bool {
    let id = identifier(principal);
    same_text(principal, &me.fqn) || same_text(id, &me.object_id) || same_text(id, &me.upn)
}

fn assigned_to_me(assignment: &Assignment, me: &Me) -> bool {
    assignment.fqn.as_deref().is_some_and(|fqn| is_me(fqn, me))
        || same_text(&assignment.object_id, &me.object_id)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verb {
    /// `.add`: keeps everyone already there.
    Add,
    /// `.drop`: removes only those named.
    Drop,
    /// `.set`: replaces everyone who has the role.
    Set,
}

/// What a change does to the person making it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelfImpact {
    None,
    RemovesYou,
    /// A group is removed, and membership in it is not known.
    MaybeThroughGroup,
    CouldNotCheck,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refused {
    /// Who has the role now could not be read.
    CurrentUnknown,
    NoPrincipals,
    NotOffered,
    /// Someone in the role has no name a command can use, so a `.set` could
    /// not be undone.
    UnnamedHolder(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoleChange {
    pub command: String,
    way_back: WayBack,
    /// The change was made on a follower whose list does not say who held
    /// which role, so this opposite command is an undo only if everyone named
    /// by an `.add` lacked the role before, or by a `.drop` held it.
    pub unsure_undo: Option<(Verb, String)>,
    pub self_impact: SelfImpact,
    /// Nobody holds the role on this object afterwards.
    pub leaves_nobody: bool,
    /// Principals named by an `.add` that already have the role.
    pub already: Vec<String>,
    /// Principals named by a `.drop` that are not in the list.
    pub not_found: Vec<String>,
    /// Holders a `.set` removes.
    pub removed: Vec<String>,
}

impl RoleChange {
    /// Everyone named already has the role, or already lacks it.
    pub fn changes_nothing(&self) -> bool {
        self.way_back == WayBack::ValueOnly(String::new())
    }

    pub fn script(&self, words: &ScriptWords) -> String {
        assemble(&self.command, &self.way_back, words)
    }
}

fn command(verb: Verb, target: &Target, role: Role, who: &[String], note: &str) -> String {
    let verb = match verb {
        Verb::Add => ".add",
        Verb::Drop => ".drop",
        Verb::Set => ".set",
    };
    let head = format!("{verb} {} {}", target.reference(), role.keyword());
    if who.is_empty() {
        return format!("{head} none");
    }
    let who: Vec<String> = who.iter().map(|p| literal(p)).collect();
    let mut out = format!("{head} ({})", who.join(", "));
    if !note.trim().is_empty() {
        out.push_str(&format!(" {}", literal(note.trim())));
    }
    out
}

/// Plan a change of `role` on `target`. An empty `who` is allowed only for
/// `.set`, where it clears the role.
pub fn change_role(
    verb: Verb,
    target: &Target,
    role: Role,
    who: &[String],
    note: &str,
    current: Option<&Current>,
    me: Option<&Me>,
) -> Result<RoleChange, Refused> {
    if !target.roles().contains(&role) || (verb == Verb::Set && !target.can_set()) {
        return Err(Refused::NotOffered);
    }
    if who.is_empty() && verb != Verb::Set {
        return Err(Refused::NoPrincipals);
    }
    let command_text = command(verb, target, role, who, note);
    let list = match current.ok_or(Refused::CurrentUnknown)? {
        Current::List(list) => list,
        Current::Override { raw, .. } => {
            let hit = who.iter().any(|p| me.is_some_and(|me| is_me(p, me)));
            // Microsoft documents `.add` and `.drop` here but nothing that
            // sets the list, and shows no role in it. Only an empty list
            // settles who held the role: nobody.
            let nobody = override_principals(raw).is_some_and(|list| list.is_empty());
            let opposite = match verb {
                Verb::Add => Verb::Drop,
                Verb::Drop | Verb::Set => Verb::Add,
            };
            let undo = command(opposite, target, role, who, "");
            let (way_back, unsure_undo) = match verb {
                Verb::Add if nobody => (WayBack::Command(undo), None),
                Verb::Drop if nobody => (WayBack::ValueOnly(String::new()), None),
                _ => (WayBack::ValueOnly(raw.clone()), Some((verb, undo))),
            };
            let drops_nothing = verb == Verb::Drop && nobody;
            return Ok(RoleChange {
                command: command_text,
                way_back,
                unsure_undo,
                self_impact: match (verb, role, me) {
                    _ if drops_nothing => SelfImpact::None,
                    (Verb::Drop, Role::Admins, None) => SelfImpact::CouldNotCheck,
                    (Verb::Drop, Role::Admins, _) if hit => SelfImpact::RemovesYou,
                    (Verb::Drop, Role::Admins, _) if who.iter().any(|p| is_group(p)) => {
                        SelfImpact::MaybeThroughGroup
                    }
                    _ => SelfImpact::None,
                },
                leaves_nobody: false,
                already: Vec::new(),
                not_found: if drops_nothing {
                    who.to_vec()
                } else {
                    Vec::new()
                },
                removed: Vec::new(),
            });
        }
    };
    if verb == Verb::Set
        && let Some(odd) = list
            .iter()
            .find(|a| a.origin == Origin::Here && a.role.is_none())
    {
        return Err(Refused::UnnamedHolder(odd.who()));
    }
    let holders: Vec<&Assignment> = list
        .iter()
        .filter(|a| a.origin == Origin::Here && a.role == Some(role))
        .collect();
    let named = |a: &Assignment| who.iter().any(|p| names(p, a));
    let (held, fresh): (Vec<String>, Vec<String>) = who
        .iter()
        .cloned()
        .partition(|p| holders.iter().any(|a| names(p, a)));

    let gone: Vec<&Assignment> = match verb {
        Verb::Add => Vec::new(),
        Verb::Drop => holders.iter().copied().filter(|a| named(a)).collect(),
        Verb::Set => holders.iter().copied().filter(|a| !named(a)).collect(),
    };
    let fqns = |of: &[&Assignment]| -> Result<Vec<String>, Refused> {
        of.iter()
            .map(|a| a.fqn.clone().ok_or_else(|| Refused::UnnamedHolder(a.who())))
            .collect()
    };
    // The way back touches only what this change really alters: dropping a
    // principal that was there before would take away access it already had.
    let nothing = || WayBack::ValueOnly(String::new());
    let way_back = match verb {
        Verb::Add if fresh.is_empty() => nothing(),
        Verb::Add => WayBack::Command(command(Verb::Drop, target, role, &fresh, "")),
        Verb::Drop if gone.is_empty() => nothing(),
        Verb::Drop => WayBack::Command(command(Verb::Add, target, role, &fqns(&gone)?, "")),
        Verb::Set => WayBack::Command(command(Verb::Set, target, role, &fqns(&holders)?, "")),
    };

    let kept_by_cluster = |me: &Me| {
        list.iter().any(|a| {
            a.origin != Origin::Here && a.role == Some(Role::Admins) && assigned_to_me(a, me)
        })
    };
    let self_impact = if role != Role::Admins || gone.is_empty() {
        SelfImpact::None
    } else {
        match me {
            None => SelfImpact::CouldNotCheck,
            Some(me) if kept_by_cluster(me) => SelfImpact::None,
            Some(me) if gone.iter().any(|a| assigned_to_me(a, me)) => SelfImpact::RemovesYou,
            Some(me) => {
                let stays = holders
                    .iter()
                    .any(|a| !gone.contains(a) && assigned_to_me(a, me));
                let group = |a: &&Assignment| {
                    a.kind.to_ascii_lowercase().contains("group")
                        || a.fqn.as_deref().is_some_and(is_group)
                };
                if !stays && gone.iter().any(group) {
                    SelfImpact::MaybeThroughGroup
                } else {
                    SelfImpact::None
                }
            }
        }
    };
    let removed = gone.iter().map(|a| a.who()).collect();
    Ok(RoleChange {
        command: command_text,
        way_back,
        unsure_undo: None,
        self_impact,
        leaves_nobody: match verb {
            Verb::Add => false,
            Verb::Drop => !holders.is_empty() && gone.len() == holders.len(),
            Verb::Set => who.is_empty(),
        },
        already: if verb == Verb::Add { held } else { Vec::new() },
        not_found: if verb == Verb::Drop {
            fresh
        } else {
            Vec::new()
        },
        removed,
    })
}

/// How a follower combines its own principals with the leader's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Modification {
    /// Only the leader's.
    None,
    /// The leader's and its own.
    Union,
    /// Only its own.
    Replace,
}

impl Modification {
    pub const ALL: [Self; 3] = [Self::None, Self::Union, Self::Replace];

    pub fn keyword(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Union => "union",
            Self::Replace => "replace",
        }
    }
}

/// The script that changes how a follower combines principals. `None` when
/// `current` is not a follower's.
pub fn modification_script(
    database: &str,
    to: Modification,
    current: &Current,
    words: &ScriptWords,
) -> Option<String> {
    let Current::Override { kind, .. } = current else {
        return None;
    };
    let command = |kind: &str| {
        format!(
            ".alter {} principals-modification-kind = {kind}",
            Target::Follower(database.to_string()).reference()
        )
    };
    let old = Modification::ALL
        .into_iter()
        .find(|m| m.keyword().eq_ignore_ascii_case(kind));
    let way_back = match old {
        Some(old) => WayBack::Command(command(old.keyword())),
        None => WayBack::ValueOnly(kind.clone()),
    };
    Some(assemble(&command(to.keyword()), &way_back, words))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policies::script::tests::live;

    const COLUMNS: &[&str] = &[
        "Role",
        "PrincipalType",
        "PrincipalDisplayName",
        "PrincipalObjectId",
        "PrincipalFQN",
    ];
    const ABBI: &[&str] = &[
        "Database D Admin",
        "Microsoft Entra user",
        "Abbi (upn: abbi@fabrikam.com)",
        "11111111-1111-1111-1111-111111111111",
        "aaduser=11111111-1111-1111-1111-111111111111;t",
    ];
    const TEAM: &[&str] = &[
        "Database D Admin",
        "Microsoft Entra group",
        "Team",
        "22222222-2222-2222-2222-222222222222",
        "aadgroup=22222222-2222-2222-2222-222222222222;t",
    ];

    fn database() -> Target {
        Target::Database("D".into())
    }

    fn current(rows: &[&[&str]]) -> Current {
        parse_current(&database(), &RawTable::from_text(COLUMNS, rows)).expect("list")
    }

    fn abbi() -> Me {
        Me {
            object_id: ABBI[3].into(),
            upn: "abbi@fabrikam.com".into(),
            fqn: ABBI[4].into(),
        }
    }

    fn plan(verb: Verb, who: &[&str], current: &Current, me: Option<&Me>) -> RoleChange {
        let who: Vec<String> = who.iter().map(|p| p.to_string()).collect();
        change_role(verb, &database(), Role::Admins, &who, "", Some(current), me).expect("change")
    }

    #[test]
    fn roles_and_where_they_come_from_are_read_from_their_names() {
        let table = RawTable::from_text(
            COLUMNS,
            &[
                &["Table T Admin", "", "", "", "a"],
                &["Database D Unrestricted Viewer", "", "", "", "b"],
                &["AllDatabasesMonitor", "", "", "", "c"],
                &["Table T Something", "", "", "", ""],
            ],
        );
        let Some(Current::List(list)) = parse_current(&Target::Table("T".into()), &table) else {
            panic!("no list");
        };
        let read: Vec<_> = list.iter().map(|a| (a.role, a.origin)).collect();
        assert_eq!(
            read,
            [
                (Some(Role::Admins), Origin::Here),
                (Some(Role::UnrestrictedViewers), Origin::Database),
                (Some(Role::Monitors), Origin::Cluster),
                (None, Origin::Here),
            ]
        );
        assert_eq!(list[3].fqn, None);
    }

    #[test]
    fn a_list_that_was_not_read_is_not_an_empty_one() {
        let mut table = RawTable::from_text(COLUMNS, &[ABBI]);
        table.truncated = true;
        assert_eq!(parse_current(&database(), &table), None);
        let other = RawTable::from_text(&["Something"], &[]);
        assert_eq!(parse_current(&database(), &other), None);
        for verb in [Verb::Add, Verb::Drop, Verb::Set] {
            assert_eq!(
                change_role(
                    verb,
                    &database(),
                    Role::Admins,
                    &["aaduser=x@y.com".into()],
                    "",
                    None,
                    None
                ),
                Err(Refused::CurrentUnknown)
            );
        }
    }

    #[test]
    fn losing_your_own_admin_role_is_noticed_however_you_are_named() {
        let list = current(&[ABBI, TEAM]);
        let me = abbi();
        for name in ["aaduser=abbi@fabrikam.com", ABBI[4]] {
            let change = plan(Verb::Drop, &[name], &list, Some(&me));
            assert_eq!(change.self_impact, SelfImpact::RemovesYou, "{name}");
            assert_eq!(
                plan(Verb::Drop, &[name], &list, None).self_impact,
                SelfImpact::CouldNotCheck
            );
        }
        let set = plan(Verb::Set, &["aaduser=other@fabrikam.com"], &list, Some(&me));
        assert_eq!(set.self_impact, SelfImpact::RemovesYou);
        assert_eq!(set.removed.len(), 2);
        // Keeping yourself by address counts, though the list has the ID.
        let set = plan(Verb::Set, &["aaduser=abbi@fabrikam.com"], &list, Some(&me));
        assert_eq!(set.self_impact, SelfImpact::None);
        // Only in through the group, as far as anyone can tell.
        let set = plan(Verb::Drop, &[TEAM[4]], &current(&[TEAM]), Some(&me));
        assert_eq!(set.self_impact, SelfImpact::MaybeThroughGroup);
        assert!(set.leaves_nobody);
    }

    #[test]
    fn a_cluster_admin_stays_one() {
        let mut cluster = ABBI.to_vec();
        cluster[0] = "AllDatabasesAdmin";
        let list = current(&[ABBI, &cluster]);
        let change = plan(Verb::Drop, &[ABBI[4]], &list, Some(&abbi()));
        assert_eq!(change.self_impact, SelfImpact::None);
    }

    #[test]
    fn the_way_back_undoes_only_what_changed() {
        let list = current(&[ABBI]);
        let new = "aadgroup=new@fabrikam.com";
        let change = plan(Verb::Add, &["aaduser=abbi@fabrikam.com", new], &list, None);
        let script = change.script(&ScriptWords::default());
        assert_eq!(live(&script), std::slice::from_ref(&change.command));
        assert!(script.contains("// .drop database ['D'] admins ('aadgroup=new@fabrikam.com')"));
        assert_eq!(change.already, ["aaduser=abbi@fabrikam.com"]);

        let change = plan(Verb::Set, &[], &list, None);
        assert_eq!(change.command, ".set database ['D'] admins none");
        assert!(change.leaves_nobody);
        assert!(
            change
                .script(&ScriptWords::default())
                .contains("// .set database ['D'] admins ('aaduser=11111111")
        );
    }

    #[test]
    fn a_holder_without_a_name_stops_a_set() {
        let mut nameless = ABBI.to_vec();
        nameless[4] = "";
        assert_eq!(
            change_role(
                Verb::Set,
                &database(),
                Role::Admins,
                &[],
                "",
                Some(&current(&[&nameless])),
                None
            ),
            Err(Refused::UnnamedHolder(ABBI[2].into()))
        );
    }

    #[test]
    fn a_role_not_recognised_names_the_person_not_the_role() {
        let refused = |row: &[&str]| {
            change_role(
                Verb::Set,
                &database(),
                Role::Admins,
                &[],
                "",
                Some(&current(&[row])),
                None,
            )
        };
        let mut odd = ABBI.to_vec();
        odd[0] = "Database D Something";
        assert_eq!(refused(&odd), Err(Refused::UnnamedHolder(ABBI[2].into())));
        odd[2] = "";
        assert_eq!(refused(&odd), Err(Refused::UnnamedHolder(ABBI[4].into())));
        odd[4] = "";
        assert_eq!(refused(&odd), Err(Refused::UnnamedHolder(ABBI[3].into())));
    }

    #[test]
    fn principals_are_checked_and_quoted() {
        use PrincipalType as T;
        let id = "33333333-3333-3333-3333-333333333333";
        assert_eq!(
            principal(T::User, "a@b.com", ""),
            Ok("aaduser=a@b.com".into())
        );
        assert_eq!(
            principal(T::ManagedIdentity, id, "t.com"),
            Ok(format!("aadapp={id};t.com"))
        );
        for (kind, text, problem) in [
            (T::User, " ", PrincipalProblem::Empty),
            (T::User, "abbi", PrincipalProblem::NeedsAddress),
            (T::App, "my app", PrincipalProblem::BadCharacters),
            (T::App, "myapp", PrincipalProblem::NeedsId),
            (T::App, id, PrincipalProblem::NeedsTenant),
            (T::Group, "Team A", PrincipalProblem::NeedsTenant),
            (T::User, "a@b.com') //", PrincipalProblem::BadCharacters),
        ] {
            assert_eq!(principal(kind, text, ""), Err(problem), "{text}");
        }
        let hostile = Target::Table("a'] admins none //".into());
        let text = command(
            Verb::Add,
            &hostile,
            Role::Admins,
            &["x')\n.drop".into()],
            "n'",
        );
        assert_eq!(
            text,
            r".add table ['a\'] admins none //'] admins ('x\')\n.drop') 'n\''"
        );
    }

    #[test]
    fn a_follower_keeps_its_old_override_as_text() {
        let table = RawTable::from_text(
            &[
                "AuthorizedPrincipalsOverride",
                "AuthorizedPrincipalsModificationKind",
            ],
            &[&[
                r#"[{"Principal":{"FullyQualifiedName":"aaduser=a"}}]"#,
                "Union",
            ]],
        );
        let target = Target::Follower("D".into());
        let current = parse_current(&target, &table).expect("override");
        let Current::Override { raw, .. } = &current else {
            panic!("not an override");
        };
        assert_eq!(override_principals(raw), Some(vec!["aaduser=a".into()]));
        let who = ["aaduser=b@c.com".to_string()];
        let set = change_role(
            Verb::Set,
            &target,
            Role::Admins,
            &who,
            "",
            Some(&current),
            None,
        );
        assert_eq!(set, Err(Refused::NotOffered));
        let script = modification_script(
            "D",
            Modification::Replace,
            &current,
            &ScriptWords::default(),
        )
        .expect("script");
        assert_eq!(
            live(&script),
            [".alter follower database ['D'] principals-modification-kind = replace"]
        );
        assert!(
            script
                .contains("// .alter follower database ['D'] principals-modification-kind = union")
        );
    }

    #[test]
    fn a_follower_change_is_undone_only_when_the_old_list_settles_it() {
        let target = Target::Follower("D".into());
        let who = ["aaduser=b@c.com".to_string()];
        let plan = |verb, raw: &str| {
            let current = Current::Override {
                raw: raw.into(),
                kind: "None".into(),
            };
            change_role(verb, &target, Role::Viewers, &who, "", Some(&current), None)
                .expect("change")
        };
        let add = ".add follower database ['D'] viewers ('aaduser=b@c.com')";
        let drop = ".drop follower database ['D'] viewers ('aaduser=b@c.com')";
        for raw in ["null", "[]"] {
            let change = plan(Verb::Add, raw);
            assert_eq!(change.unsure_undo, None);
            let script = change.script(&ScriptWords::default());
            assert_eq!(live(&script), [add]);
            assert!(script.contains(&format!("// {drop}")), "{script}");
            assert!(plan(Verb::Drop, raw).changes_nothing());
        }
        let held = r#"[{"Principal":{"FullyQualifiedName":"aaduser=x;t"}}]"#;
        for raw in [held, "not json"] {
            for (verb, undo) in [(Verb::Add, drop), (Verb::Drop, add)] {
                let change = plan(verb, raw);
                assert_eq!(change.unsure_undo, Some((verb, undo.to_string())));
                assert!(!change.changes_nothing());
                let script = change.script(&ScriptWords::default());
                assert!(script.contains(&format!("// {raw}")), "{script}");
            }
        }
    }

    #[test]
    fn who_i_am_needs_something_to_compare() {
        let table = |json: &str| RawTable::from_text(&["details"], &[&[json]]);
        assert_eq!(parse_me(&table("{}")), None);
        assert_eq!(parse_me(&table("null")), None);
        let me = parse_me(&table(r#"{"ObjectId":"o","UserPrincipalName":"a@b"}"#));
        assert_eq!(me.map(|me| me.upn), Some("a@b".to_string()));
    }
}
