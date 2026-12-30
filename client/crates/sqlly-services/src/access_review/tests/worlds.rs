//! Small made-up servers, checked against a plain evaluator of who can do what.
//!
//! Whatever part of a revoke script ran, nobody may be able to do more than before. A comparison
//! may not pass when anyone can do more than before. The evaluators below follow what SQL Server
//! 2022 and MySQL 8.4 did when it was tried on them, and share no code with the product.

use std::collections::{BTreeMap, BTreeSet};

use super::fifth_review::member;
use super::third_review::{on_engine, right};
use super::*;

pub(super) const WORLDS: u64 = 3000;

pub(super) struct Dice(pub(super) u64);

impl Dice {
    pub(super) fn roll(&mut self, sides: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) % sides as u64) as usize
    }

    pub(super) fn one_in(&mut self, n: usize) -> bool {
        self.roll(n) == 0
    }

    pub(super) fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.roll(from.len())]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Effect {
    Allow,
    Deny,
    /// The column was revoked while the right on the table stayed.
    Except,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Rule {
    who: &'static str,
    what: &'static str,
    on: &'static str,
    column: Option<&'static str>,
    effect: Effect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct In {
    who: &'static str,
    role: &'static str,
    automatic: bool,
    by_switching: bool,
}

#[derive(Debug, Clone, Default)]
struct World {
    rules: BTreeSet<Rule>,
    members: Vec<In>,
    /// People in the Windows group.
    group: BTreeSet<&'static str>,
    /// Database user and the login it belongs to.
    users: BTreeMap<&'static str, &'static str>,
    /// Accounts that are switched off.
    off: BTreeSet<&'static str>,
    owners: BTreeSet<(&'static str, &'static str)>,
    /// MySQL accounts that exist.
    accounts: BTreeSet<&'static str>,
}

/// One thing a reviewer can mark, as the world knows it.
#[derive(Debug, Clone, PartialEq)]
enum Row {
    Rule(Rule),
    In(In),
    Account(&'static str),
    Owner,
}

impl World {
    fn above(
        &self,
        start: BTreeSet<&'static str>,
        uses: impl Fn(&In) -> bool,
    ) -> BTreeSet<&'static str> {
        let mut found = start;
        loop {
            let before = found.len();
            for m in self.members.iter().filter(|m| uses(m)) {
                if found.contains(m.who) {
                    found.insert(m.role);
                }
            }
            if found.len() == before {
                return found;
            }
        }
    }

    /// What the engine does with the statement for this row.
    fn revoke(&mut self, row: &Row) {
        match row {
            Row::In(m) => self.members.retain(|x| x != m),
            Row::Account(who) => {
                self.off.insert(who);
            }
            Row::Owner => panic!("no statement gives something away"),
            Row::Rule(r) => {
                self.rules.remove(r);
                let same = |x: &Rule| (x.who, x.what, x.on) == (r.who, r.what, r.on);
                if let Some(column) = r.column {
                    let whole =
                        |x: &Rule| same(x) && x.column.is_none() && x.effect == Effect::Allow;
                    if self.rules.iter().any(whole) {
                        self.rules.insert(Rule {
                            column: Some(column),
                            effect: Effect::Except,
                            ..r.clone()
                        });
                    }
                } else {
                    // Its columns go with the table, and partial revokes with the global right.
                    let global = r.on == "*.*";
                    self.rules.retain(|x| {
                        !(same(x) && x.column.is_some()
                            || global
                                && x.effect == Effect::Deny
                                && (x.who, x.what) == (r.who, r.what))
                    });
                }
            }
        }
    }
}

// ---- SQL Server ----

const ANN: &str = "CORP\\ann";
const BOB: &str = "CORP\\bob";
const GROUP: &str = "CORP\\Fin";
const TABLES: [(&str, &str); 2] = [("hr.pay", "schema:hr"), ("fin.gl", "schema:fin")];
const COLUMNS: [&str; 2] = ["id", "amount"];
const DATA: [&str; 2] = ["SELECT", "INSERT"];

fn server_side(who: &str) -> bool {
    who.starts_with("server:")
}

fn login_id(login: &str) -> &'static str {
    match login {
        ANN => "server:CORP\\ann",
        BOB => "server:CORP\\bob",
        _ => "server:CORP\\Fin",
    }
}

fn sql_server_can(w: &World, login: &str, what: &str, table: usize, column: &str) -> bool {
    let (table, schema) = TABLES[table];
    if w.off.contains(login_id(login)) {
        return false;
    }
    let mut start = BTreeSet::from([login_id(login), "public"]);
    start.extend(
        w.users
            .iter()
            .filter(|(_, l)| **l == login)
            .map(|(u, _)| *u),
    );
    if w.group.contains(login) {
        start.extend([login_id(GROUP), GROUP]);
    }
    let me = w.above(start, |_| true);
    if me.contains("server:sysadmin") {
        return true;
    }
    let mine = |effect: Effect| {
        w.rules
            .iter()
            .filter(move |r| r.effect == effect)
            .filter(|r| me.contains(r.who))
    };
    let reaches = |r: &Rule| {
        [table, schema, "database:current", "server:current"].contains(&r.on)
            && (r.what == what
                || r.what == "CONTROL"
                || r.what == "CONTROL SERVER"
                || r.what == "SELECT ALL USER SECURABLES" && what == "SELECT")
            && r.column.is_none_or(|c| c == column)
    };
    let exactly = |r: &Rule| r.on == table && r.what == what;
    let has_column = mine(Effect::Allow).any(|r| exactly(r) && r.column == Some(column));
    let denied = mine(Effect::Deny).any(|r| {
        // A right on the column outlives a DENY on its table.
        reaches(r) && !(exactly(r) && r.column.is_none() && has_column)
    });
    if denied || what == "SELECT" && me.contains("db_denydatareader") {
        return false;
    }
    let is_hole = |r: &Rule| exactly(r) && r.column == Some(column);
    if mine(Effect::Except).any(is_hole) {
        let whole = mine(Effect::Allow).any(|r| {
            exactly(r)
                && r.column.is_none()
                && !mine(Effect::Except).any(|h| is_hole(h) && h.who == r.who)
        });
        if !whole && !has_column {
            return false;
        }
    }
    me.contains("db_owner")
        || what == "SELECT" && me.contains("db_datareader")
        || w.owners
            .iter()
            .any(|(who, on)| me.contains(who) && (*on == table || *on == schema))
        || mine(Effect::Allow).any(reaches)
}

fn sql_server_rights(w: &World) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for who in [ANN, BOB] {
        for what in DATA {
            for (n, (table, _)) in TABLES.iter().enumerate() {
                for column in COLUMNS {
                    if sql_server_can(w, who, what, n, column) {
                        out.insert(format!("{who} {what} {table}.{column}"));
                    }
                }
            }
        }
    }
    out
}

fn sql_server_rule(d: &mut Dice, w: &mut World, restricted: bool) {
    let holders = [
        "ann",
        "ann",
        "bob",
        "staff",
        "staff",
        "clerks",
        GROUP,
        "public",
        "server:CORP\\ann",
        "server:ops",
    ];
    let who = d.pick(&holders);
    let mut effect = Effect::Allow;
    if restricted && d.one_in(3) {
        effect = Effect::Deny;
    }
    let mut rule = if server_side(who) {
        let what = if effect == Effect::Allow && d.one_in(3) {
            "CONTROL SERVER"
        } else {
            "SELECT ALL USER SECURABLES"
        };
        Rule {
            who,
            what,
            on: "server:current",
            column: None,
            effect,
        }
    } else {
        let on = d.pick(&[
            "hr.pay",
            "hr.pay",
            "hr.pay",
            "fin.gl",
            "schema:hr",
            "database:current",
        ]);
        let what = d.pick(&["SELECT", "SELECT", "SELECT", "INSERT", "CONTROL"]);
        Rule {
            who,
            what,
            on,
            column: None,
            effect,
        }
    };
    let on_table = rule.on.contains('.') && rule.what == "SELECT";
    if on_table && d.one_in(3) {
        rule.column = Some(d.pick(&COLUMNS));
    }
    let same = |x: &Rule| (x.who, x.what, x.on) == (rule.who, rule.what, rule.on);
    // One grantor gives one answer for each place. Without restrictions, no row takes another along.
    if w.rules
        .iter()
        .any(|x| same(x) && (!restricted || x.column == rule.column))
    {
        return;
    }
    let whole = on_table && rule.column.is_none() && effect == Effect::Allow;
    if restricted && whole && d.one_in(2) {
        w.rules.insert(Rule {
            column: Some("amount"),
            effect: Effect::Except,
            ..rule.clone()
        });
    }
    w.rules.insert(rule);
}

const SQL_SERVER_LINKS: [(&str, &str); 14] = [
    ("ann", "staff"),
    ("ann", "staff"),
    ("ann", "clerks"),
    ("bob", "clerks"),
    ("clerks", "staff"),
    (GROUP, "staff"),
    ("ann", "db_datareader"),
    ("ann", "db_datareader"),
    ("staff", "db_datareader"),
    ("bob", "db_owner"),
    ("server:CORP\\ann", "server:ops"),
    ("server:CORP\\bob", "server:sysadmin"),
    ("ann", "db_denydatareader"),
    ("clerks", "db_denydatareader"),
];

fn sql_server_link(d: &mut Dice, w: &mut World, restricted: bool) {
    let last = SQL_SERVER_LINKS.len() - if restricted { 0 } else { 2 };
    let (who, role) = SQL_SERVER_LINKS[d.roll(last)];
    if !w.members.iter().any(|m| (m.who, m.role) == (who, role)) {
        w.members.push(In {
            who,
            role,
            automatic: true,
            by_switching: true,
        });
    }
}

fn sql_server_world(d: &mut Dice, restricted: bool) -> World {
    let mut w = World {
        users: BTreeMap::from([("ann", ANN), ("bob", BOB), (GROUP, GROUP)]),
        ..World::default()
    };
    for _ in 0..2 + d.roll(4) {
        sql_server_rule(d, &mut w, restricted);
    }
    for _ in 0..1 + d.roll(4) {
        sql_server_link(d, &mut w, restricted);
    }
    if d.one_in(4) {
        w.owners.insert(d.pick(&[
            ("ann", "schema:hr"),
            ("ann", "hr.pay"),
            ("staff", "schema:hr"),
        ]));
    }
    if d.one_in(2) {
        w.group.insert(d.pick(&[ANN, BOB]));
    }
    w
}

fn finished(mut i: AccessItem) -> AccessItem {
    i.key = i.compute_key();
    i
}

fn rows_of(engine: DatabaseType, w: &World) -> Vec<(AccessItem, Row)> {
    let mut out = Vec::new();
    // SQL Server names a login by its id with a prefix; the script shows the principal.
    let shown = |who: &'static str| {
        who.strip_prefix("server:")
            .map_or(who.to_string(), |n| format!("login {n}"))
    };
    let mut dress = |mut i: AccessItem, row: Row| {
        let who = i.principal_id.clone();
        if engine != DatabaseType::SqlServer || server_side(&who) {
            i.database = None;
        }
        if let Some(login) = w.users.get(who.as_str()) {
            i.login = Some((*login).to_string());
        }
        if who == "public" {
            i.flags.insert(AccountFlag::Public);
        }
        out.push((finished(i), row));
    };
    for r in &w.rules {
        let columns: Vec<&str> = r.column.into_iter().collect();
        let mut i = right(r.who, r.what, r.on, &columns);
        i.principal = shown(r.who);
        i.denied = r.effect != Effect::Allow;
        i.exception = r.effect == Effect::Except;
        dress(i, Row::Rule(r.clone()));
    }
    for m in &w.members {
        let mut i = member(m.who, m.role);
        i.principal = shown(m.who);
        i.activation = (engine != DatabaseType::SqlServer).then_some(Activation {
            automatic: m.automatic,
            by_switching: m.by_switching,
        });
        dress(i, Row::In(*m));
    }
    let accounts: Vec<&'static str> = match engine {
        DatabaseType::SqlServer => vec![login_id(ANN), login_id(BOB), "ann", "bob", GROUP],
        _ => w.accounts.iter().copied().collect(),
    };
    for who in accounts {
        let mut i = item(who, "CONNECT", Elevation::None);
        i.kind = AssignmentKind::Account;
        i.principal = shown(who);
        if w.off.contains(who) {
            i.flags.insert(AccountFlag::Disabled);
        }
        dress(i, Row::Account(who));
    }
    for (who, on) in &w.owners {
        let mut i = right(who, "OWNER", on, &[]);
        i.kind = AssignmentKind::Ownership;
        dress(i, Row::Owner);
    }
    out
}

fn review_of(engine: DatabaseType, w: &World) -> AccessReview {
    let items = rows_of(engine, w).into_iter().map(|(i, _)| i).collect();
    let mut r = on_engine(engine, items);
    if engine == DatabaseType::SqlServer {
        r.groups = vec![GroupExpansion {
            server: ADDRESS.to_string(),
            group: GROUP.to_string(),
            status: GroupStatus::Expanded,
            source: GroupSource::Server,
            notes: Vec::new(),
            members: w
                .group
                .iter()
                .map(|p| GroupMember {
                    name: (*p).to_string(),
                    kind: MemberKind::Person,
                    path: vec![GROUP.to_string()],
                })
                .collect(),
        }];
    }
    r
}

/// The heads of the parts of the script that have a statement, in order.
fn parts_that_run(script: &str) -> Vec<String> {
    let lines: Vec<&str> = script.lines().collect();
    let mut head = "";
    let mut out: Vec<String> = Vec::new();
    for (n, line) in lines.iter().enumerate() {
        if lines
            .get(n + 1)
            .is_some_and(|l| l.starts_with("-- Decided by "))
        {
            head = line.trim_start_matches("-- ");
        }
        let is_sql = !line.is_empty() && !line.starts_with("--") && !line.starts_with("USE ");
        if is_sql && out.last().is_none_or(|last| last != head) {
            out.push(head.to_string());
        }
    }
    out
}

type Rights = fn(&World) -> BTreeSet<String>;

/// Marks some rows, and runs the script one part after the other. Returns how many parts ran and
/// how many rows were marked.
fn run_script(
    engine: DatabaseType,
    w: &World,
    d: &mut Dice,
    rights: Rights,
    reasons: &mut BTreeMap<String, usize>,
) -> Result<(usize, usize), String> {
    let rows = rows_of(engine, w);
    let one = d.one_in(4).then(|| d.roll(rows.len()));
    let marked: Vec<&(AccessItem, Row)> = rows
        .iter()
        .enumerate()
        .filter(|(n, (_, row))| {
            *row != Row::Owner && one.map_or_else(|| d.one_in(2), |one| one == *n)
        })
        .map(|(_, r)| r)
        .collect();
    if marked.is_empty() {
        return Ok((0, 0));
    }
    let mut review = review_of(engine, w);
    let keys: Vec<String> = marked.iter().map(|(i, _)| i.key.clone()).collect();
    record_decision(&mut review, &keys, Decision::Revoke, "Lee", "", AT).expect("they are there");
    nothing_runs(&review);
    let script = super::super::revoke::revoke_script(&review, true)
        .remove(0)
        .text;
    count_reasons(&script, reasons);
    let before = rights(w);
    let mut now = w.clone();
    let ran = parts_that_run(&script);
    for head in &ran {
        let (_, row) = marked
            .iter()
            .find(|(i, _)| format!("{}: {}", i.principal, i.describe()) == *head)
            .unwrap_or_else(|| panic!("no row for {head}: {script}"));
        now.revoke(row);
        let more: Vec<String> = rights(&now).difference(&before).cloned().collect();
        if !more.is_empty() {
            return Err(format!("after {head:?}: {more:?}\n{w:#?}\n{script}"));
        }
    }
    Ok((ran.len(), marked.len()))
}

/// The script people get has comments only.
pub(super) fn nothing_runs(review: &AccessReview) {
    for script in build_revoke_script(review) {
        let runs = |l: &&str| !l.is_empty() && !l.starts_with("--");
        assert_eq!(
            script.text.split(['\n', '\r']).find(runs),
            None,
            "{}",
            script.text
        );
        assert_eq!(script.statements, 0);
        assert!(script.by_hand > 0);
    }
}

/// How often each sentence is a reason to leave a step to a person.
pub(super) fn count_reasons(script: &str, into: &mut BTreeMap<String, usize>) {
    for line in script.lines() {
        let Some(text) = line.strip_prefix("-- BY HAND: ") else {
            continue;
        };
        let text = text.split(" If it is right, run: ").next().unwrap_or(text);
        let sentences: BTreeSet<String> = text
            .split_inclusive(". ")
            .map(|s| s.trim().chars().take(70).collect())
            .collect();
        for sentence in sentences {
            *into.entry(sentence).or_default() += 1;
        }
    }
}

pub(super) fn print_reasons(engine: DatabaseType, reasons: BTreeMap<String, usize>) {
    let mut most: Vec<_> = reasons.into_iter().collect();
    most.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    for (reason, n) in most.into_iter().take(14) {
        println!("reason {engine:?}: {n} {reason}");
    }
}

/// Every world is tried, so that the message says how common a mistake is.
pub(super) fn report(what: &str, wrong: Vec<String>) {
    if let Some(first) = wrong.first() {
        panic!(
            "{what}: wrong in {} of {WORLDS} worlds. The first: {first}",
            wrong.len()
        );
    }
}

fn scripts(
    engine: DatabaseType,
    make: impl Fn(&mut Dice) -> World,
    rights: Rights,
) -> (usize, usize) {
    let mut wrong = Vec::new();
    let mut total = (0, 0);
    let mut reasons = BTreeMap::new();
    for seed in 0..WORLDS {
        let mut d = Dice(seed);
        let w = make(&mut d);
        match run_script(engine, &w, &mut d, rights, &mut reasons) {
            Ok((ran, marked)) => total = (total.0 + ran, total.1 + marked),
            Err(why) => wrong.push(format!("seed {seed}, {why}")),
        }
    }
    report("a script opened something", wrong);
    print_reasons(engine, reasons);
    total
}

#[test]
fn no_part_of_a_sql_server_script_opens_anything() {
    let (ran, marked) = scripts(MS, |d| sql_server_world(d, true), sql_server_rights);
    // Most of these worlds have a DENY or a closed column somewhere.
    assert!(ran * 20 > marked, "only {ran} of {marked} ran");
}

const MS: DatabaseType = DatabaseType::SqlServer;

fn without_columns(d: &mut Dice, restricted: bool) -> World {
    let mut w = sql_server_world(d, restricted);
    w.rules.retain(|r| r.column.is_none());
    w
}

/// Also without rights for the whole server, for `public` and for the Windows group.
fn only_ordinary_accounts(d: &mut Dice, restricted: bool) -> World {
    let mut w = without_columns(d, restricted);
    let ordinary = |who: &str| !server_side(who) && who != "public" && who != GROUP;
    w.rules.retain(|r| ordinary(r.who));
    w.members.retain(|m| ordinary(m.who));
    w
}

#[test]
fn plain_steps_run_where_nothing_is_held_back() {
    for (engine, make, rights) in [
        (
            MS,
            sql_server_world as fn(&mut Dice, bool) -> World,
            sql_server_rights as Rights,
        ),
        (MS, without_columns, sql_server_rights),
        (MS, only_ordinary_accounts, sql_server_rights),
        (DatabaseType::MySql, mysql_world, mysql_rights),
        (DatabaseType::Postgres, role_world, role_rights),
    ] {
        let (ran, marked) = scripts(engine, |d| make(d, false), rights);
        println!("{engine:?}: {ran} of {marked} run where nothing is held back");
        assert!(marked > 3000, "{engine:?}: {marked}");
        assert!(ran * 5 > marked, "{engine:?}: only {ran} of {marked} ran");
    }
}

// ---- MySQL ----

const LOCAL: &str = "'ann'@'localhost'";
const ANYWHERE: &str = "'ann'@'%'";
const OTHER: &str = "'bob'@'%'";
const ROLE: &str = "'staff'@'%'";
const SCHEMAS: [&str; 3] = ["d1", "d2", "d_1"];

/// How a name in a grant matches a schema. Only these are used.
fn fits(pattern: &str, schema: &str) -> bool {
    match pattern {
        "d1.*" => schema == "d1",
        "d_.*" => schema.len() == 2,
        "d%.*" => true,
        "d\\_1.*" => schema == "d_1",
        _ => false,
    }
}

/// `by_host` first compares hosts, as MySQL does for an account; without it, names are compared as
/// text, as it does once roles are in use.
fn mysql_can(
    w: &World,
    person: (&str, &str),
    what: &str,
    schema: &str,
    by_host: bool,
    uses: &dyn Fn(&In) -> bool,
) -> bool {
    let (user, host) = person;
    let matching: Vec<&'static str> = match (user, host) {
        ("ann", "localhost") => vec![LOCAL, ANYWHERE],
        ("ann", _) => vec![ANYWHERE],
        _ => vec![OTHER],
    };
    let Some(account) = matching.iter().find(|a| w.accounts.contains(**a)) else {
        return false;
    };
    if w.off.contains(account) {
        return false;
    }
    let me = w.above(BTreeSet::from([*account]), uses);
    let rules = |effect: Effect| {
        w.rules
            .iter()
            .filter(move |r| r.effect == effect && r.what == what)
    };
    let global: Vec<&Rule> = rules(Effect::Allow)
        .filter(|r| r.on == "*.*" && me.contains(r.who))
        .collect();
    let closed = |g: &&Rule| rules(Effect::Deny).any(|r| r.who == g.who && fits(r.on, schema));
    if global.iter().any(|g| !closed(g)) {
        return true;
    }
    // Every kind of right counts here: a row for INSERT keeps another row's SELECT away.
    let table = format!("{schema}.t");
    // With a role active, other accounts that match no longer count.
    let alone = me.len() == 1;
    [false, true].iter().any(|of_table| {
        let rows: Vec<&Rule> = w
            .rules
            .iter()
            .filter(|r| {
                r.effect == Effect::Allow
                    && (me.contains(r.who) || alone && matching.contains(&r.who))
            })
            .filter(|r| {
                if *of_table {
                    r.on == table
                } else {
                    fits(r.on, schema)
                }
            })
            .collect();
        let rank = |r: &Rule| {
            let host =
                usize::from(r.who != LOCAL && *account == LOCAL && matching.contains(&r.who));
            let name = r.on.find(['%', '_']).map_or(0, |at| 100 - at);
            if by_host {
                (host, name, r.on)
            } else {
                (0, 0, r.on)
            }
        };
        let best = rows.iter().map(|r| rank(r)).min();
        rows.iter().any(|r| Some(rank(r)) == best && r.what == what)
    })
}

fn mysql_rights(w: &World) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for person in [
        ("ann", "localhost"),
        ("ann", "elsewhere"),
        ("bob", "elsewhere"),
    ] {
        for schema in SCHEMAS {
            for what in DATA {
                for by_host in [true, false] {
                    let automatic = mysql_can(w, person, what, schema, by_host, &|m| m.automatic);
                    let switched = mysql_can(w, person, what, schema, by_host, &|_| true);
                    for (how, can) in [("", automatic), (" with every role", switched)] {
                        if can {
                            out.insert(format!(
                                "{person:?} {what} {schema} by_host={by_host}{how}"
                            ));
                        }
                    }
                }
            }
        }
    }
    out
}

fn mysql_rule(d: &mut Dice, w: &mut World, restricted: bool) {
    let who = d.pick(&[LOCAL, LOCAL, ANYWHERE, ANYWHERE, OTHER, ROLE]);
    let who = if restricted || who != LOCAL {
        who
    } else {
        ANYWHERE
    };
    let what = d.pick(&DATA);
    let on = if restricted {
        d.pick(&[
            "*.*", "d1.*", "d1.*", "d_.*", "d_.*", "d%.*", "d%.*", "d\\_1.*", "d1.t",
        ])
    } else {
        d.pick(&["*.*", "d1.*", "d1.t", "d\\_1.*"])
    };
    let rule = Rule {
        who,
        what,
        on,
        column: None,
        effect: Effect::Allow,
    };
    if restricted && on == "*.*" && d.one_in(2) {
        w.rules.insert(Rule {
            on: "d1.*",
            effect: Effect::Deny,
            ..rule.clone()
        });
    }
    w.rules.insert(rule);
}

fn mysql_world(d: &mut Dice, restricted: bool) -> World {
    let mut w = World {
        accounts: BTreeSet::from([ANYWHERE, OTHER, ROLE]),
        ..World::default()
    };
    if restricted {
        w.accounts.insert(LOCAL);
    }
    for _ in 0..2 + d.roll(4) {
        mysql_rule(d, &mut w, restricted);
    }
    for who in [LOCAL, ANYWHERE, OTHER] {
        if w.accounts.contains(who) && d.one_in(3) {
            w.members.push(In {
                who,
                role: ROLE,
                automatic: d.one_in(2),
                by_switching: true,
            });
        }
    }
    w
}

#[test]
fn no_part_of_a_mysql_script_opens_anything() {
    let (ran, marked) = scripts(DatabaseType::MySql, |d| mysql_world(d, true), mysql_rights);
    assert!(ran * 10 > marked, "only {ran} of {marked} ran");
}

// ---- PostgreSQL: rights only add up, but a role can be switched off ----

fn role_rights(w: &World) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for who in ["ann", "bob"] {
        if w.off.contains(who) {
            continue;
        }
        let becomes = w.above(BTreeSet::from([who]), |m| m.by_switching);
        let has = w.above(becomes, |m| m.automatic);
        for r in w.rules.iter().filter(|r| has.contains(r.who)) {
            out.insert(format!("{who} {} {}", r.what, r.on));
        }
    }
    out
}

fn role_rule(d: &mut Dice, w: &mut World) {
    w.rules.insert(Rule {
        who: d.pick(&["ann", "bob", "staff", "clerks"]),
        what: d.pick(&DATA),
        on: d.pick(&["hr.pay", "fin.gl"]),
        column: None,
        effect: Effect::Allow,
    });
}

fn role_world(d: &mut Dice, _: bool) -> World {
    let mut w = World {
        accounts: BTreeSet::from(["ann", "bob"]),
        ..World::default()
    };
    for _ in 0..2 + d.roll(3) {
        role_rule(d, &mut w);
    }
    for (who, role) in [
        ("ann", "staff"),
        ("ann", "clerks"),
        ("bob", "clerks"),
        ("clerks", "staff"),
    ] {
        if d.one_in(2) {
            w.members.push(In {
                who,
                role,
                automatic: d.one_in(2),
                by_switching: d.one_in(2),
            });
        }
    }
    w
}

// ---- Comparisons ----

/// What a review could not show.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Missing {
    Nothing,
    /// The rights in the database, and what was read says so.
    Rights,
    /// The format before this one.
    OlderFormat,
}

fn as_reviewed(engine: DatabaseType, w: &World, missing: Missing) -> AccessReview {
    let mut r = review_of(engine, w);
    match missing {
        Missing::Nothing => {}
        Missing::Rights => {
            r.items.retain(|i| !i.denied);
            for s in &mut r.scopes {
                *s = scope(s.database.as_deref(), ScopeState::Partial);
            }
        }
        Missing::OlderFormat => {
            r.items.retain(|i| !i.exception);
            for i in &mut r.items {
                i.activation = None;
            }
            r.format_version = 2;
        }
    }
    r
}

/// Whether a scheduled run would pass: exit code 0.
pub(super) fn passes(c: &Comparison, current: &AccessReview) -> bool {
    let kinds = [
        ChangeKind::Escalated,
        ChangeKind::Added,
        ChangeKind::AccessStays,
        ChangeKind::MemberAdded,
    ];
    c.unexpected(&kinds).is_empty()
        && c.outstanding_revokes.is_empty()
        && !current.is_incomplete()
        && !c.has_unconfirmed(current)
}

fn comparisons(
    engine: DatabaseType,
    make: impl Fn(&mut Dice) -> World,
    change: impl Fn(&mut Dice, &mut World),
    rights: Rights,
) {
    let (mut wrong, mut grew, mut quiet) = (Vec::new(), 0, 0);
    for seed in 0..WORLDS {
        let mut d = Dice(seed);
        let before = make(&mut d);
        let mut after = before.clone();
        // One change most of the time: a second one could hide that the first went unseen.
        for _ in 0..if d.one_in(4) { 2 } else { 1 } {
            change(&mut d, &mut after);
        }
        let missing = match d.roll(6) {
            0 => Missing::Rights,
            1 => Missing::OlderFormat,
            _ => Missing::Nothing,
        };
        let was = as_reviewed(engine, &before, missing);
        let is = as_reviewed(engine, &after, Missing::Nothing);
        let c = compare_reviews(&was, &is, &[], TODAY);
        let more: Vec<String> = rights(&after)
            .difference(&rights(&before))
            .cloned()
            .collect();
        if !more.is_empty() {
            grew += 1;
            if passes(&c, &is) {
                wrong.push(format!(
                    "seed {seed}, {missing:?}: {more:?}\nbefore {before:#?}\nafter {after:#?}\n{:#?}",
                    c.changes
                ));
            }
        } else if passes(&c, &is) {
            quiet += 1;
        }
    }
    report("more access passed as nothing", wrong);
    assert!(grew > 200, "only {grew} worlds gave anyone more");
    assert!(quiet > 200, "only {quiet} comparisons pass");
}

fn drop_one<T: Clone + Ord>(d: &mut Dice, from: &mut BTreeSet<T>) -> Option<T> {
    let all: Vec<T> = from.iter().cloned().collect();
    let one = (!all.is_empty()).then(|| all[d.roll(all.len())].clone())?;
    from.remove(&one);
    Some(one)
}

fn drop_link(d: &mut Dice, w: &mut World) {
    if !w.members.is_empty() {
        let n = d.roll(w.members.len());
        w.members.remove(n);
    }
}

#[test]
fn a_sql_server_comparison_never_passes_when_someone_can_do_more() {
    comparisons(
        MS,
        |d| sql_server_world(d, true),
        |d, w| match d.roll(8) {
            0..=2 => {
                if let Some(r) = drop_one(d, &mut w.rules)
                    && r.column.is_none()
                {
                    w.revoke(&Row::Rule(r));
                }
            }
            3 | 4 => drop_link(d, w),
            5 => {
                w.group = match w.group.len() {
                    0 => BTreeSet::from([ANN]),
                    _ => BTreeSet::new(),
                }
            }
            6 => {
                w.users = BTreeMap::from([("ann", BOB), ("bob", ANN), (GROUP, GROUP)]);
            }
            _ => sql_server_rule(d, w, true),
        },
        sql_server_rights,
    );
}

#[test]
fn a_mysql_comparison_never_passes_when_someone_can_do_more() {
    comparisons(
        DatabaseType::MySql,
        |d| mysql_world(d, true),
        |d, w| match d.roll(8) {
            0..=2 => {
                if let Some(r) = drop_one(d, &mut w.rules) {
                    w.revoke(&Row::Rule(r));
                }
            }
            3 => drop_link(d, w),
            4 | 5 => {
                if let Some(m) = w.members.first_mut() {
                    m.automatic = !m.automatic;
                }
            }
            6 => {
                w.accounts.remove(LOCAL);
                w.rules.retain(|r| r.who != LOCAL);
                w.members.retain(|m| m.who != LOCAL);
            }
            _ => mysql_rule(d, w, true),
        },
        mysql_rights,
    );
}

#[test]
fn a_comparison_never_passes_when_a_role_starts_to_apply() {
    comparisons(
        DatabaseType::Postgres,
        |d| role_world(d, true),
        |d, w| {
            if w.members.is_empty() || d.one_in(4) {
                match d.roll(3) {
                    0 => role_rule(d, w),
                    1 => drop_link(d, w),
                    _ => drop(drop_one(d, &mut w.rules)),
                }
                return;
            }
            let n = d.roll(w.members.len());
            let m = &mut w.members[n];
            match d.roll(2) {
                0 => m.automatic = !m.automatic,
                _ => m.by_switching = !m.by_switching,
            }
        },
        role_rights,
    );
}
