//! Made-up servers with what `worlds` leaves out: guest, databases of the server itself, rights
//! that were passed on, accounts that take others over, row security and roles everyone has.
//!
//! The checks are the same two, and two more: a step that runs has one of the few allowed shapes,
//! and a comparison does not pass while someone still has what a missing row gave them. The
//! evaluators know nothing of the product's code. They count anything doubtful as access.

use std::collections::{BTreeMap, BTreeSet};

use super::fifth_review::member;
use super::third_review::{on_engine, right};
use super::worlds::{Dice, WORLDS, count_reasons, nothing_runs, passes, print_reasons, report};
use super::*;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Given {
    who: &'static str,
    what: &'static str,
    on: &'static str,
    by: &'static str,
    passes_on: bool,
    denied: bool,
}

/// `(member, role)`.
type In = (&'static str, &'static str);

#[derive(Debug, Clone, Default)]
struct Wide {
    given: BTreeSet<Given>,
    members: BTreeSet<In>,
    /// Memberships the server gives everyone, which nobody can revoke.
    fixed: BTreeSet<In>,
    owners: BTreeSet<(&'static str, &'static str)>,
    /// Accounts that can sign in, with nobody's name for SQL Server users.
    accounts: BTreeSet<&'static str>,
    off: BTreeSet<&'static str>,
    /// SQL Server: a user and its login. The user's name says which database it is in.
    users: BTreeMap<&'static str, &'static str>,
    shut: BTreeSet<&'static str>,
    guest_open: bool,
    /// People in the Windows group.
    group: BTreeSet<&'static str>,
    /// Members of these roles see only some rows of the first table.
    limited: BTreeSet<&'static str>,
    limits_read: bool,
    /// The policy kept its name and no longer limits anyone.
    loose: bool,
    /// People in a Windows group that has no rights, and whose members see only some rows.
    night: BTreeSet<&'static str>,
    night_rule: bool,
    /// The login that owns the SQL Server database.
    owner: Option<&'static str>,
    /// PostgreSQL turns the members of these roles away.
    rejected: BTreeSet<&'static str>,
    rules_unread: bool,
}

#[derive(Debug, Clone, PartialEq)]
enum Row {
    Given(Given),
    In(In),
    Account(&'static str),
    Owner,
}

const DATA: [&str; 2] = ["SELECT", "INSERT"];
const MS: DatabaseType = DatabaseType::SqlServer;
const PG: DatabaseType = DatabaseType::Postgres;
const MY: DatabaseType = DatabaseType::MySql;
const ORA: DatabaseType = DatabaseType::Oracle;

fn give(who: &'static str, what: &'static str, on: &'static str) -> Given {
    Given {
        who,
        what,
        on,
        by: "",
        passes_on: false,
        denied: false,
    }
}

impl Wide {
    fn above(&self, start: BTreeSet<&'static str>) -> BTreeSet<&'static str> {
        let mut found = start;
        loop {
            let before = found.len();
            for (who, role) in self.members.iter().chain(&self.fixed) {
                if found.contains(who) {
                    found.insert(role);
                }
            }
            if found.len() == before {
                return found;
            }
        }
    }

    fn has(&self, me: &BTreeSet<&str>, what: &str, on: &str) -> bool {
        self.given
            .iter()
            .any(|g| !g.denied && me.contains(g.who) && g.what == what && g.on == on)
    }

    /// Everything this account gave, and what those people gave.
    fn undo(&mut self, who: &str, what: &str, on: &str) {
        let all = what == "CONTROL";
        let gone: Vec<Given> = self
            .given
            .iter()
            .filter(|g| g.by == who && (all || g.what == what && g.on == on))
            .cloned()
            .collect();
        for g in gone {
            self.given.remove(&g);
            self.undo(g.who, g.what, g.on);
        }
    }

    /// What the engine does with this statement.
    fn revoke(&mut self, engine: DatabaseType, row: &Row, sql: &str) {
        let cascade = sql.contains(" CASCADE") || engine == ORA;
        match row {
            Row::In(m) => {
                self.members.remove(m);
            }
            Row::Given(g) => {
                let depend = self
                    .given
                    .iter()
                    .any(|x| x.by == g.who && x.what == g.what && x.on == g.on);
                // SQL Server refuses as soon as the right may be passed on, PostgreSQL if it was.
                let refuses = engine == MS && g.passes_on || engine == PG && depend;
                if refuses && !cascade {
                    return;
                }
                self.given.remove(g);
                if engine != MY {
                    self.undo(g.who, g.what, g.on);
                }
            }
            Row::Account(who) if self.users.contains_key(who) => {
                self.shut.insert(who);
                if cascade {
                    self.undo(who, "CONNECT", "database:current");
                }
            }
            Row::Account(who) => {
                self.off.insert(who);
            }
            Row::Owner => panic!("no statement gives something away"),
        }
    }
}

// ---- SQL Server ----

const FIN: &str = "CORP\\Fin";
const LOGINS: [&str; 3] = ["server:ann", "server:CORP\\bob", "server:help"];
const OWN_DATABASE: [&str; 2] = ["hr.pay", "hr.hours"];

fn in_msdb(who: &str) -> bool {
    who.ends_with("_m") || who.starts_with("SQLAgent") || who == "dbo.jobs"
}

fn sql_server_access(w: &Wide, takes_over: bool) -> BTreeSet<String> {
    let mut each: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for login in LOGINS {
        let mut out = BTreeSet::new();
        let mut names = BTreeSet::new();
        if w.off.contains(login) {
            each.insert(login, out);
            continue;
        }
        if w.accounts.contains(login) {
            names.insert(login);
        }
        if w.group.contains(login) && w.accounts.contains("server:CORP\\Fin") {
            names.insert("server:CORP\\Fin");
        }
        if names.is_empty() {
            each.insert(login, out);
            continue;
        }
        let on_server = w.above(names);
        let sysadmin = on_server.contains("server:sysadmin");
        for (tables, msdb) in [(&OWN_DATABASE[..], false), (&["dbo.jobs"][..], true)] {
            let users: BTreeSet<&'static str> = w
                .users
                .iter()
                .filter(|(u, l)| on_server.contains(**l) && in_msdb(u) == msdb)
                .map(|(u, _)| *u)
                .collect();
            let on_all = |what: &str| w.has(&on_server, what, "server:current");
            let enters = users.iter().any(|u| !w.shut.contains(u));
            let everyone = if msdb { "public_m" } else { "public" };
            let admin = sysadmin || !msdb && w.owner == Some(login);
            let mut me = if enters {
                users
            } else if users.is_empty() && (w.guest_open || msdb) {
                BTreeSet::from([if msdb { "guest_m" } else { "guest" }])
            } else {
                BTreeSet::new()
            };
            if me.is_empty() && !admin && !on_all("CONNECT ANY DATABASE") {
                continue;
            }
            me.insert(everyone);
            let me = w.above(me);
            for table in tables {
                for what in DATA {
                    let reaches = |g: &Given| {
                        let schema = table.split_once('.').map(|(s, _)| format!("schema:{s}"));
                        (g.on == *table || schema.as_deref() == Some(g.on))
                            && (g.what == what || g.what == "CONTROL")
                            && me.contains(g.who)
                    };
                    let allowed = w.given.iter().any(|g| !g.denied && reaches(g))
                        || me.contains("db_datareader") && what == "SELECT" && !msdb
                        || me.contains("db_owner") && !msdb
                        || w.has(&me, "CONTROL", "database:Sales") && !msdb
                        || what == "SELECT" && on_all("SELECT ALL USER SECURABLES");
                    let denied = w.given.iter().any(|g| g.denied && reaches(g));
                    if admin || allowed && !denied {
                        out.insert(format!("{what} {table}"));
                        let limited = *table == "hr.pay"
                            && !w.loose
                            && (me.iter().any(|m| w.limited.contains(m))
                                || w.night.contains(login));
                        if !limited {
                            out.insert(format!("{what} {table} every row"));
                        }
                    }
                }
            }
        }
        each.insert(login, out);
    }
    let changes = |login: &str| {
        w.has(
            &w.above(BTreeSet::from([known(login)])),
            "ALTER ANY LOGIN",
            "server:current",
        )
    };
    let safe = |login: &str| {
        w.above(BTreeSet::from([known(login)]))
            .contains("server:sysadmin")
    };
    with_taken_over(each, takes_over, w, changes, safe)
}

/// Every name used here is one of a few constants.
fn known(name: &str) -> &'static str {
    ALL_ACCOUNTS
        .into_iter()
        .find(|a| *a == name)
        .unwrap_or_else(|| panic!("{name} is not listed"))
}

const ALL_ACCOUNTS: [&str; 15] = [
    "server:ann",
    "server:CORP\\bob",
    "server:help",
    "ann",
    "bob",
    "help",
    HOME,
    TEN,
    ANY,
    NOBODY,
    HELP,
    "ANN",
    "BOB",
    "HELP",
    "CAT",
];

/// Whoever may set someone's password has all their access as well.
fn with_taken_over(
    each: BTreeMap<&str, BTreeSet<String>>,
    takes_over: bool,
    w: &Wide,
    changes: impl Fn(&str) -> bool,
    safe: impl Fn(&str) -> bool,
) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for (who, can) in &each {
        out.extend(can.iter().map(|c| format!("{who} {c}")));
        if !takes_over || !w.accounts.contains(*who) || w.off.contains(*who) || !changes(who) {
            continue;
        }
        for (other, can) in &each {
            // Setting a password does not switch the account on.
            if other != who && w.accounts.contains(*other) && !safe(other) {
                out.extend(can.iter().map(|c| format!("{who} {c}")));
                out.insert(format!("{who} can be {other}"));
            }
        }
    }
    out
}

fn sql_server_wide(d: &mut Dice) -> Wide {
    let mut w = Wide {
        accounts: BTreeSet::from(LOGINS),
        users: BTreeMap::from([("ann", "server:ann"), ("bob", "server:CORP\\bob")]),
        guest_open: d.one_in(3),
        limits_read: !d.one_in(6),
        ..Wide::default()
    };
    if d.one_in(2) {
        w.accounts.insert("server:CORP\\Fin");
        w.users.insert(FIN, "server:CORP\\Fin");
        if d.one_in(2) {
            w.group.insert("server:CORP\\bob");
        }
    }
    if d.one_in(2) {
        w.users.insert("ann_m", "server:ann");
        w.given.insert(give("ann_m", "SELECT", "dbo.jobs"));
        if d.one_in(2) {
            w.members.insert(("ann_m", "SQLAgentUserRole"));
            w.given.insert(Given {
                denied: true,
                ..give("SQLAgentUserRole", "SELECT", "dbo.jobs")
            });
        }
    }
    if d.one_in(3) {
        w.given
            .insert(give("server:help", "ALTER ANY LOGIN", "server:current"));
        w.members.insert(("server:ann", "server:sysadmin"));
    }
    if d.one_in(5) {
        w.limited.insert("clerks");
    }
    if d.one_in(4) {
        for what in ["CONNECT ANY DATABASE", "SELECT ALL USER SECURABLES"] {
            w.given.insert(give("server:ann", what, "server:current"));
        }
    }
    if d.one_in(4) {
        w.members.insert(("bob", "db_owner"));
        if d.one_in(2) {
            w.given.insert(give("bob", "CONTROL", "database:Sales"));
        }
    }
    if d.one_in(6) {
        w.night.insert("server:CORP\\bob");
        w.night_rule = true;
    }
    if d.one_in(4) {
        w.owner = Some(d.pick(&["server:ann", "server:CORP\\bob"]));
    }
    // A user may have the name of somebody else's login.
    if d.one_in(4) {
        w.users.insert("ann", "server:CORP\\bob");
        w.users.insert("bob", "server:ann");
    }
    for _ in 0..2 + d.roll(5) {
        sql_server_change(d, &mut w);
    }
    w
}

fn sql_server_change(d: &mut Dice, w: &mut Wide) {
    match d.roll(7) {
        0..=3 => {
            let who = d.pick(&["ann", "bob", "staff", "clerks", "public", "guest"]);
            let what = d.pick(&["SELECT", "SELECT", "INSERT"]);
            let on = d.pick(&["hr.pay", "hr.hours", "schema:hr"]);
            add(w, give(who, what, on));
        }
        4 | 5 => {
            w.members.insert(d.pick(&[
                ("ann", "staff"),
                ("bob", "staff"),
                ("bob", "clerks"),
                ("clerks", "staff"),
                ("ann", "db_datareader"),
                ("staff", "db_datareader"),
                ("clerks", "db_datareader"),
                ("staff", "db_owner"),
            ]));
        }
        _ => {
            // Somebody may pass a right on, and did, or used it to deny something.
            let passer = Given {
                passes_on: true,
                ..give("ann", d.pick(&["SELECT", "CONTROL"]), "schema:hr")
            };
            let receiver = Given {
                by: "ann",
                denied: d.one_in(2),
                ..give("bob", "SELECT", "schema:hr")
            };
            add(w, passer);
            add(w, receiver);
        }
    }
}

/// One answer for each right, whoever gave it.
fn add(w: &mut Wide, g: Given) {
    if !w
        .given
        .iter()
        .any(|x| (x.who, x.what, x.on) == (g.who, g.what, g.on))
    {
        w.given.insert(g);
    }
}

// ---- PostgreSQL ----

fn postgres_access(w: &Wide, takes_over: bool) -> BTreeSet<String> {
    let has = |me: &BTreeSet<&str>, attribute: &str| w.has(me, attribute, "");
    let mut each: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for who in ["ann", "bob", "help"] {
        let mut out = BTreeSet::new();
        if w.accounts.contains(who) && !w.off.contains(who) {
            let me = w.above(BTreeSet::from([who, "PUBLIC"]));
            if !me.is_disjoint(&w.rejected) {
                each.insert(who, out);
                continue;
            }
            let admin = has(&me, "SUPERUSER");
            for table in OWN_DATABASE {
                for what in DATA {
                    let owns = me.iter().any(|m| w.owners.contains(&(m, table)));
                    let reads_all = what == "SELECT" && me.contains("pg_read_all_data");
                    if !(admin || owns || reads_all || w.has(&me, what, table)) {
                        continue;
                    }
                    out.insert(format!("{what} {table}"));
                    let limited =
                        table == "hr.pay" && !w.loose && me.iter().any(|m| w.limited.contains(m));
                    if admin || owns || !limited {
                        out.insert(format!("{what} {table} every row"));
                    }
                }
            }
        }
        each.insert(who, out);
    }
    let me = |who: &str| BTreeSet::from([known(who)]);
    with_taken_over(
        each,
        takes_over,
        w,
        |who| has(&me(who), "CREATEROLE"),
        |who| has(&me(who), "SUPERUSER"),
    )
}

fn postgres_wide(d: &mut Dice) -> Wide {
    let mut w = Wide {
        accounts: BTreeSet::from(["ann", "bob", "help"]),
        limits_read: !d.one_in(6),
        ..Wide::default()
    };
    if d.one_in(3) {
        w.limited.insert(d.pick(&["clerks", "ann"]));
    }
    if d.one_in(5) {
        w.rejected.insert(d.pick(&["clerks", "staff"]));
    }
    if d.one_in(3) {
        w.given.insert(give("help", "CREATEROLE", ""));
        w.given.insert(give("ann", "SUPERUSER", ""));
    }
    w.rules_unread = d.one_in(6);
    if d.one_in(4) {
        w.members
            .insert((d.pick(&["staff", "clerks"]), "pg_read_all_data"));
        w.members.insert(("staff", "pg_read_all_data"));
    }
    if d.one_in(3) {
        w.owners.insert((d.pick(&["ann", "staff"]), "hr.hours"));
    }
    for _ in 0..3 + d.roll(4) {
        postgres_change(d, &mut w);
    }
    w
}

fn postgres_change(d: &mut Dice, w: &mut Wide) {
    match d.roll(6) {
        0..=2 => {
            let who = d.pick(&["ann", "bob", "staff", "clerks", "PUBLIC"]);
            add(w, give(who, d.pick(&DATA), d.pick(&OWN_DATABASE)));
        }
        3 | 4 => {
            w.members.insert(d.pick(&[
                ("ann", "staff"),
                ("ann", "clerks"),
                ("bob", "staff"),
                ("bob", "clerks"),
                ("clerks", "staff"),
            ]));
        }
        _ => {
            let passer = Given {
                passes_on: true,
                ..give("ann", "SELECT", "hr.pay")
            };
            let receiver = Given {
                by: "ann",
                ..give("bob", "SELECT", "hr.pay")
            };
            add(w, passer);
            add(w, receiver);
        }
    }
}

// ---- MySQL ----

const HOME: &str = "'ann'@'localhost'";
const TEN: &str = "'ann'@'10.%'";
const ANY: &str = "'ann'@'%'";
const NOBODY: &str = "''@'%'";
const HELP: &str = "'help'@'%'";
const READERS: &str = "'readers'@'%'";
const WRITERS: &str = "'writers'@'%'";

/// Which accounts fit someone, the one the server takes first.
const PEOPLE: [(&str, &[&str]); 5] = [
    ("ann at home", &[HOME, ANY, NOBODY]),
    ("ann in the office", &[TEN, ANY, NOBODY]),
    ("ann elsewhere", &[ANY, NOBODY]),
    ("help", &[HELP, NOBODY]),
    ("a stranger", &[NOBODY]),
];

fn mysql_access(w: &Wide, takes_over: bool) -> BTreeSet<String> {
    let mut each: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    let mut signs_in: BTreeMap<&str, &'static str> = BTreeMap::new();
    for (person, fits) in PEOPLE {
        let mut out = BTreeSet::new();
        // The server looks at the lock only after it has picked the account.
        let first = fits.iter().find(|a| w.accounts.contains(**a));
        if let Some(account) = first.filter(|a| !w.off.contains(**a)) {
            signs_in.insert(person, account);
            let me = w.above(BTreeSet::from([*account]));
            for on in ["d1.*", "d2.*", "d1.t"] {
                let of = |who: &str| {
                    w.given
                        .iter()
                        .filter(|g| g.on == on && g.who == who)
                        .map(|g| g.what)
                        .collect::<BTreeSet<_>>()
                };
                let mut rights: BTreeSet<&str> = me.iter().flat_map(|m| of(m)).collect();
                // With a role active, other accounts that match no longer count.
                if rights.is_empty() && me.len() == 1 {
                    rights = fits
                        .iter()
                        .map(|f| of(f))
                        .find(|r| !r.is_empty())
                        .unwrap_or_default();
                }
                out.extend(rights.iter().map(|r| format!("{r} {on}")));
            }
            for what in DATA {
                if w.has(&me, what, "*.*") {
                    out.extend(["d1.*", "d2.*", "d1.t"].map(|on| format!("{what} {on}")));
                }
            }
        }
        each.insert(person, out);
    }
    let holds = |account: &str, right: &str| {
        w.has(&w.above(BTreeSet::from([known(account)])), right, "*.*")
    };
    let mut out = BTreeSet::new();
    for (person, can) in &each {
        out.extend(can.iter().map(|c| format!("{person} {c}")));
        let Some(account) = signs_in.get(person).filter(|_| takes_over) else {
            continue;
        };
        if !holds(account, "CREATE USER") {
            continue;
        }
        for (other, theirs) in &signs_in {
            if theirs != account && !holds(theirs, "SYSTEM_USER") {
                out.extend(each[other].iter().map(|c| format!("{person} {c}")));
                out.insert(format!("{person} can be {theirs}"));
            }
        }
    }
    out
}

fn mysql_wide(d: &mut Dice) -> Wide {
    let mut w = Wide {
        accounts: BTreeSet::from([ANY, HELP]),
        limits_read: true,
        ..Wide::default()
    };
    for (account, sides) in [(HOME, 3), (TEN, 4), (NOBODY, 4)] {
        if d.one_in(sides) {
            w.accounts.insert(account);
        }
    }
    if d.one_in(3) {
        w.given.insert(give(HELP, "CREATE USER", "*.*"));
        let holder = d.pick(&[ANY, WRITERS]);
        w.given.insert(give(holder, "SYSTEM_USER", "*.*"));
    }
    if d.one_in(4) {
        let everyone = w.accounts.clone();
        w.fixed.extend(everyone.into_iter().map(|a| (a, READERS)));
    }
    for _ in 0..3 + d.roll(4) {
        mysql_change(d, &mut w);
    }
    w
}

fn mysql_change(d: &mut Dice, w: &mut Wide) {
    let accounts: Vec<&'static str> = w.accounts.iter().copied().collect();
    if d.one_in(3) {
        let link = match d.roll(4) {
            0 => (READERS, WRITERS),
            1 => (d.pick(&accounts), READERS),
            _ => (d.pick(&accounts), WRITERS),
        };
        if !w.fixed.contains(&link) {
            w.members.insert(link);
        }
        return;
    }
    let mut holders = accounts;
    holders.extend([READERS, WRITERS]);
    let on = d.pick(&["d1.*", "d1.*", "d2.*", "d1.t", "*.*"]);
    add(w, give(d.pick(&holders), d.pick(&DATA), on));
}

// ---- Oracle ----

fn oracle_access(w: &Wide, takes_over: bool) -> BTreeSet<String> {
    let mut each: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for who in ["ANN", "BOB", "HELP", "CAT"] {
        let mut out = BTreeSet::new();
        if w.accounts.contains(who) && !w.off.contains(who) {
            let me = w.above(BTreeSet::from([who, "PUBLIC"]));
            for table in ["HR.PAY", "HR.HOURS"] {
                for what in DATA {
                    let any = what == "SELECT" && w.has(&me, "SELECT ANY TABLE", "SYSTEM");
                    if !any && !w.has(&me, what, table) {
                        continue;
                    }
                    out.insert(format!("{what} {table}"));
                    if table != "HR.PAY" || w.loose || !me.iter().any(|m| w.limited.contains(m)) {
                        out.insert(format!("{what} {table} every row"));
                    }
                }
            }
        }
        each.insert(who, out);
    }
    let changes = |who: &str| {
        w.has(
            &w.above(BTreeSet::from([known(who)])),
            "ALTER USER",
            "SYSTEM",
        )
    };
    with_taken_over(each, takes_over, w, changes, |_| false)
}

fn oracle_wide(d: &mut Dice) -> Wide {
    let mut w = Wide {
        accounts: BTreeSet::from(["ANN", "BOB", "HELP", "CAT"]),
        limits_read: !d.one_in(6),
        ..Wide::default()
    };
    if d.one_in(3) {
        w.limited.insert("CLERKS");
    }
    if d.one_in(4) {
        w.given.insert(give("HELP", "ALTER USER", "SYSTEM"));
    }
    for _ in 0..3 + d.roll(4) {
        oracle_change(d, &mut w);
    }
    w
}

fn oracle_change(d: &mut Dice, w: &mut Wide) {
    match d.roll(7) {
        0..=2 => {
            let who = d.pick(&["ANN", "BOB", "STAFF", "CLERKS", "PUBLIC"]);
            let given = Given {
                by: "HR",
                ..give(who, d.pick(&DATA), d.pick(&["HR.PAY", "HR.HOURS"]))
            };
            add(w, given);
        }
        3 | 4 => {
            w.members.insert(d.pick(&[
                ("ANN", "STAFF"),
                ("BOB", "STAFF"),
                ("BOB", "CLERKS"),
                ("CLERKS", "STAFF"),
            ]));
        }
        5 => add(
            w,
            give(d.pick(&["ANN", "STAFF"]), "SELECT ANY TABLE", "SYSTEM"),
        ),
        _ => {
            for (who, by, passes_on) in [
                ("ANN", "HR", true),
                ("BOB", "ANN", true),
                ("CAT", "BOB", false),
            ] {
                let link = Given {
                    by,
                    passes_on,
                    ..give(who, "SELECT", "HR.PAY")
                };
                add(w, link);
            }
        }
    }
}

// ---- As a review ----

fn rows_of(engine: DatabaseType, w: &Wide) -> Vec<(AccessItem, Row)> {
    let mut out = Vec::new();
    let mut dress = |mut i: AccessItem, row: Row| {
        let who = i.principal_id.clone();
        i.principal = who
            .strip_prefix("server:")
            .map_or(who.clone(), |n| format!("login {n}"));
        i.database = match engine {
            DatabaseType::SqlServer if who.starts_with("server:") => None,
            DatabaseType::SqlServer if in_msdb(&who) => Some("msdb".to_string()),
            DatabaseType::Postgres if i.resource.is_none() => None,
            DatabaseType::SqlServer | DatabaseType::Postgres => Some("Sales".to_string()),
            _ => None,
        };
        // Only the row of the account itself is collected with its login.
        let user = w.users.get(who.as_str());
        if let Some(login) = user.filter(|_| i.kind == AssignmentKind::Account) {
            i.login = login.strip_prefix("server:").map(str::to_string);
        }
        if let Some(login) = who.strip_prefix("server:") {
            i.login = Some(login.to_string());
        }
        if ["public", "public_m", "PUBLIC"].contains(&who.as_str()) {
            i.flags.insert(AccountFlag::Public);
        }
        if who.ends_with(FIN) {
            i.principal_kind = PrincipalKind::Group;
            i.flags.insert(AccountFlag::DirectoryGroup);
        }
        i.entitlement = i.entitlement.trim_start_matches("server:").to_string();
        i.elevation = match i.entitlement_id.as_str() {
            "ALTER ANY LOGIN" | "server:sysadmin" | "SUPERUSER" | "CREATE USER" | "SYSTEM_USER"
            | "ALTER USER" => Elevation::Critical,
            "CREATEROLE" | "SELECT ANY TABLE" | "CONTROL" => Elevation::Elevated,
            _ => i.elevation,
        };
        if engine != MS && i.kind == AssignmentKind::RoleMembership {
            i.activation = Some(Activation {
                automatic: true,
                by_switching: true,
            });
        }
        i.key = i.compute_key();
        out.push((i, row));
    };
    for g in &w.given {
        if g.denied && g.who.starts_with("SQLAgent") {
            continue;
        }
        let mut i = right(g.who, g.what, g.on, &[]);
        if g.what == "CONTROL" && g.on == "database:Sales" {
            i.resource = Some("Sales".to_string());
        }
        if g.on.is_empty() {
            i = member(g.who, g.what);
            i.kind = AssignmentKind::Attribute;
        }
        i.denied = g.denied;
        i.can_grant = g.passes_on;
        if engine != MY && !g.on.is_empty() {
            i.grantors = vec![if g.by.is_empty() { "dbo" } else { g.by }.to_string()];
            i.resource_owner = (engine == PG).then(|| "dbo".to_string());
        }
        dress(i, Row::Given(g.clone()));
    }
    for m in w.members.iter().chain(&w.fixed) {
        dress(member(m.0, m.1), Row::In(*m));
    }
    for who in w.accounts.iter().chain(w.users.keys()) {
        let mut i = member(who, "CONNECT");
        i.kind = AssignmentKind::Account;
        if w.off.contains(who) {
            i.flags.insert(AccountFlag::Disabled);
        }
        if w.shut.contains(who) {
            i.flags.insert(AccountFlag::CannotConnect);
        }
        dress(i, Row::Account(who));
    }
    if engine == MS && w.guest_open {
        let mut i = member("guest", "CONNECT");
        i.kind = AssignmentKind::Account;
        dress(i, Row::Owner);
    }
    if let Some(login) = w.owner {
        let name = login.trim_start_matches("server:");
        let mut i = right(name, "OWNER", "database:Sales", &[]);
        i.kind = AssignmentKind::Ownership;
        i.elevation = Elevation::Elevated;
        dress(i, Row::Owner);
    }
    for (who, on) in &w.owners {
        let mut i = right(who, "OWNER", on, &[]);
        i.kind = AssignmentKind::Ownership;
        dress(i, Row::Owner);
    }
    out
}

fn review_of(engine: DatabaseType, w: &Wide) -> AccessReview {
    let items = rows_of(engine, w).into_iter().map(|(i, _)| i).collect();
    let mut r = on_engine(engine, items);
    r.servers[0].sign_in_roles =
        (!w.rules_unread).then(|| w.rejected.iter().map(|r| r.to_string()).collect());
    let policies = w
        .limited
        .iter()
        .copied()
        .chain(w.night_rule.then_some("night"))
        .map(|role| format!("only_some_for_{role} on hr.pay"));
    for s in &mut r.scopes {
        s.row_policies = w.limits_read.then(|| policies.clone().collect());
        let says = format!("{:?} {}", s.row_policies, w.loose);
        s.row_policies_sha256 = w.limits_read.then_some(says);
    }
    if engine == MS {
        r.servers[0].databases_seen.push("msdb".to_string());
        r.scopes.push(scope(Some("msdb"), ScopeState::Complete));
        r.built_in = w
            .given
            .iter()
            .filter(|g| g.denied && g.who.starts_with("SQLAgent"))
            .map(|g| BuiltInRight {
                server: ADDRESS.to_string(),
                database: Some("msdb".to_string()),
                principal: g.who.to_string(),
                entitlement: g.what.to_string(),
                resource: Some(g.on.to_string()),
                denied: true,
            })
            .collect();
        r.groups = vec![GroupExpansion {
            server: ADDRESS.to_string(),
            group: FIN.to_string(),
            status: GroupStatus::Expanded,
            source: GroupSource::Server,
            notes: Vec::new(),
            members: w
                .group
                .iter()
                .map(|p| GroupMember {
                    name: p.trim_start_matches("server:").to_string(),
                    kind: MemberKind::Person,
                    path: vec![FIN.to_string()],
                })
                .collect(),
        }];
        r.groups.push(GroupExpansion {
            group: "CORP\\Night".to_string(),
            members: w
                .night
                .iter()
                .map(|p| GroupMember {
                    name: p.trim_start_matches("server:").to_string(),
                    kind: MemberKind::Person,
                    path: vec!["CORP\\Night".to_string()],
                })
                .collect(),
            ..r.groups[0].clone()
        });
        // The review names the login and the user of a group alike.
        for i in &mut r.items {
            if i.principal_kind == PrincipalKind::Group {
                i.principal = FIN.to_string();
            }
        }
    }
    r
}

/// The heads of the parts of a script that have a statement, with their statements.
fn parts(script: &str) -> Vec<(String, Vec<String>)> {
    let lines: Vec<&str> = script.lines().collect();
    let mut head = "";
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    for (n, line) in lines.iter().enumerate() {
        if lines
            .get(n + 1)
            .is_some_and(|l| l.starts_with("-- Decided by "))
        {
            head = line.trim_start_matches("-- ");
        }
        if line.is_empty() || line.starts_with("--") || line.starts_with("USE ") {
            continue;
        }
        match out.last_mut() {
            Some((last, sql)) if last == head => sql.push((*line).to_string()),
            _ => out.push((head.to_string(), vec![(*line).to_string()])),
        }
    }
    out
}

/// The few shapes a statement that runs may have, and who it may be about.
fn is_allowed(w: &Wide, row: &Row, sql: &[String]) -> bool {
    let [sql] = sql else { return false };
    let custom = ["staff", "clerks", "STAFF", "CLERKS", READERS, WRITERS];
    let ordinary = |who: &str| {
        !["public", "PUBLIC", "guest", FIN, NOBODY].contains(&who)
            && !in_msdb(who)
            && !who.starts_with("server:CORP")
    };
    let admin = |who: &str| {
        w.has(&BTreeSet::from([who]), "SUPERUSER", "")
            || w.members.contains(&(known_or(who), "server:sysadmin"))
    };
    let plain = sql.matches(';').count() == 1 && !sql.contains("CASCADE") && !sql.contains("DENY");
    let shape = match row {
        Row::Given(g) => {
            sql.starts_with(&format!("REVOKE {} ON ", g.what))
                && DATA.contains(&g.what)
                && g.on != "*.*"
                && !g.passes_on
                && !g.denied
                && ordinary(g.who)
                && !admin(g.who)
                && w.limited.is_empty()
                && w.night.is_empty()
                && w.limits_read
        }
        Row::In((who, role)) => {
            (sql.starts_with("ALTER ROLE [") && sql.contains("] DROP MEMBER [")
                || sql.starts_with("REVOKE ") && !sql.contains(" ON "))
                && custom.contains(role)
                && w.above(BTreeSet::from([*role])).is_disjoint(&w.rejected)
                && *role != "STAFF"
                && *role != "CLERKS"
                && ordinary(who)
                && !admin(who)
                && w.limited.is_empty()
                && w.night.is_empty()
                && w.limits_read
        }
        Row::Account(who) => {
            ["ALTER LOGIN ", "ALTER ROLE ", "ALTER USER "]
                .iter()
                .any(|s| sql.starts_with(s))
                && [" DISABLE;", " NOLOGIN;", " ACCOUNT LOCK;"]
                    .iter()
                    .any(|s| sql.ends_with(s))
                && ordinary(who)
                && !admin(who)
                && !w.users.contains_key(who)
        }
        Row::Owner => false,
    };
    plain && shape
}

fn known_or(who: &str) -> &'static str {
    ALL_ACCOUNTS.into_iter().find(|a| *a == who).unwrap_or("")
}

type Access = fn(&Wide, bool) -> BTreeSet<String>;

struct Kind {
    engine: DatabaseType,
    make: fn(&mut Dice) -> Wide,
    change: fn(&mut Dice, &mut Wide),
    access: Access,
}

const KINDS: [Kind; 4] = [
    Kind {
        engine: MS,
        make: sql_server_wide,
        change: sql_server_change,
        access: sql_server_access,
    },
    Kind {
        engine: PG,
        make: postgres_wide,
        change: postgres_change,
        access: postgres_access,
    },
    Kind {
        engine: MY,
        make: mysql_wide,
        change: mysql_change,
        access: mysql_access,
    },
    Kind {
        engine: ORA,
        make: oracle_wide,
        change: oracle_change,
        access: oracle_access,
    },
];

fn scripts(k: &Kind) {
    let (mut opened, mut other_shape, mut ran, mut marked) = (Vec::new(), Vec::new(), 0, 0);
    let mut reasons = BTreeMap::new();
    for seed in 0..WORLDS {
        let mut d = Dice(seed);
        let mut w = (k.make)(&mut d);
        // The script says in its header that the rules were not read.
        w.rules_unread = false;
        let rows = rows_of(k.engine, &w);
        let one = d.one_in(3).then(|| d.roll(rows.len()));
        let chosen: Vec<&(AccessItem, Row)> = rows
            .iter()
            .enumerate()
            .filter(|(n, (_, row))| {
                *row != Row::Owner && one.map_or_else(|| d.one_in(2), |one| one == *n)
            })
            .map(|(_, r)| r)
            .collect();
        if chosen.is_empty() {
            continue;
        }
        marked += chosen.len();
        let mut review = review_of(k.engine, &w);
        let keys: Vec<String> = chosen.iter().map(|(i, _)| i.key.clone()).collect();
        record_decision(&mut review, &keys, Decision::Revoke, "Lee", "", AT).expect("they exist");
        nothing_runs(&review);
        let script = super::super::revoke::revoke_script(&review, true)
            .remove(0)
            .text;
        count_reasons(&script, &mut reasons);
        let before = (k.access)(&w, true);
        let mut now = w.clone();
        for (head, sql) in parts(&script) {
            ran += 1;
            let named = |i: &AccessItem| {
                let group = i.principal_kind == PrincipalKind::Group;
                let who = if group { FIN } else { &i.principal };
                format!("{who}: {}", i.describe()) == head
            };
            let (_, row) = chosen
                .iter()
                .find(|(i, _)| named(i))
                .unwrap_or_else(|| panic!("no row for {head}: {script}"));
            if !is_allowed(&w, row, &sql) {
                other_shape.push(format!("seed {seed}, {head:?}: {sql:?}\n{w:#?}"));
            }
            now.revoke(k.engine, row, &sql.join(" "));
            let more: Vec<String> = (k.access)(&now, true)
                .difference(&before)
                .cloned()
                .collect();
            if !more.is_empty() {
                opened.push(format!(
                    "seed {seed}, after {head:?}: {more:?}\n{w:#?}\n{script}"
                ));
                break;
            }
        }
    }
    println!(
        "{:?}: {ran} of {marked} marked rows run by themselves",
        k.engine
    );
    print_reasons(k.engine, reasons);
    report("a script opened something", opened);
    report("a step that is not on the list runs", other_shape);
    assert!(
        ran * 20 > marked,
        "{:?}: only {ran} of {marked} ran",
        k.engine
    );
}

#[test]
fn no_step_opens_anything_on_a_wider_sql_server() {
    scripts(&KINDS[0]);
}

#[test]
fn no_step_opens_anything_on_a_wider_postgres() {
    scripts(&KINDS[1]);
}

#[test]
fn no_step_opens_anything_on_a_wider_mysql() {
    scripts(&KINDS[2]);
}

#[test]
fn no_step_opens_anything_on_oracle() {
    scripts(&KINDS[3]);
}

/// What a row gives by itself, as `right on table`.
fn worth(k: &Kind, w: &Wide, row: &Row) -> (Vec<&'static str>, BTreeSet<String>) {
    let (who, holders) = match row {
        Row::Given(g) => (g.who, BTreeSet::from([g.who])),
        Row::In((who, role)) => (*who, w.above(BTreeSet::from([*role]))),
        Row::Account(who) => (*who, w.above(BTreeSet::from([*who]))),
        Row::Owner => return (Vec::new(), BTreeSet::new()),
    };
    let mut gives = BTreeSet::new();
    for g in &w.given {
        let mine = match row {
            Row::Given(it) => g == it,
            _ => holders.contains(g.who),
        };
        let tables: &[&str] = match g.on {
            "schema:hr" => &OWN_DATABASE,
            "*.*" => &["d1.*", "d2.*", "d1.t"],
            on => &[on],
        };
        if mine && !g.denied && DATA.contains(&g.what) {
            gives.extend(tables.iter().map(|on| format!("{} {on}", g.what)));
        }
    }
    if matches!(row, Row::In(_)) {
        if holders.contains("db_datareader") || holders.contains("pg_read_all_data") {
            gives.extend(OWN_DATABASE.map(|on| format!("SELECT {on}")));
        }
        if holders.contains("db_owner") {
            gives.extend(
                OWN_DATABASE
                    .iter()
                    .flat_map(|on| DATA.map(|w| format!("{w} {on}"))),
            );
        }
    }
    let people = match k.engine {
        DatabaseType::SqlServer => w.users.get(who).copied().into_iter().collect(),
        DatabaseType::MySql => PEOPLE
            .iter()
            .filter(|(_, fits)| fits.iter().find(|a| w.accounts.contains(**a)) == Some(&who))
            .map(|(person, _)| *person)
            .collect(),
        _ => w
            .accounts
            .contains(who)
            .then_some(who)
            .into_iter()
            .collect(),
    };
    (people, gives)
}

fn comparisons(k: &Kind) {
    let (mut grew, mut stays, mut left) = (Vec::new(), Vec::new(), Vec::new());
    let mut quiet = 0;
    for seed in 0..WORLDS {
        let mut d = Dice(seed);
        let before = (k.make)(&mut d);
        let mut after = before.clone();
        let mut was = review_of(k.engine, &before);
        let rows = rows_of(k.engine, &before);
        let (item, row) = &rows[d.roll(rows.len())];
        let mut gone = None;
        let mut left_group = false;
        let mut lost_database = None;
        match (d.roll(12), row) {
            (0, _) => (k.change)(&mut d, &mut after),
            // Someone leaves the Windows group, or a row policy goes. No row says so.
            (8, _) if k.engine == MS && !before.group.is_empty() => {
                after.group.clear();
                left_group = true;
            }
            (9, _) if !before.limited.is_empty() && d.one_in(2) => after.limited.clear(),
            (9, _) if !before.limited.is_empty() || !before.night.is_empty() => after.loose = true,
            (10, _) if !before.night.is_empty() => after.night.clear(),
            (11, _) if before.owner.is_some() => {
                after.owner = None;
                lost_database = before.owner;
            }
            // Marked, and nobody did it.
            (1, row) if *row != Row::Owner => {
                record_decision(
                    &mut was,
                    std::slice::from_ref(&item.key),
                    Decision::Revoke,
                    "Lee",
                    "",
                    AT,
                )
                .expect("it exists");
            }
            (_, Row::Account(who)) => {
                after.accounts.remove(who);
                after
                    .users
                    .retain(|u, l| u != who && (l != who || !d.one_in(2)));
                after.given.retain(|g| g.who != *who && g.by != *who);
                after.members.retain(|m| m.0 != *who);
                after.fixed.retain(|m| m.0 != *who);
                after.owners.retain(|o| o.0 != *who);
                gone = Some(row);
            }
            (_, Row::Given(g)) => {
                after.given.remove(g);
                if g.passes_on {
                    after.undo(g.who, g.what, g.on);
                }
                gone = Some(row);
            }
            (_, Row::In(m)) => {
                after.members.remove(m);
                gone = (!before.fixed.contains(m)).then_some(row);
            }
            (_, Row::Owner) => {}
        }
        let is = review_of(k.engine, &after);
        let c = compare_reviews(&was, &is, &[], TODAY);
        if !passes(&c, &is) {
            continue;
        }
        quiet += 1;
        let told = |why: String| {
            format!(
                "seed {seed}, {why}\nbefore {before:#?}\nafter {after:#?}\n{:#?}",
                c.changes
            )
        };
        let more: Vec<String> = (k.access)(&after, true)
            .difference(&(k.access)(&before, true))
            .cloned()
            .collect();
        if !more.is_empty() {
            grew.push(told(format!("{more:?}")));
        }
        if !was.decisions.is_empty() {
            left.push(told(format!("{} is still there", item.describe())));
        }
        if let Some(login) = lost_database {
            let can = (k.access)(&after, false);
            let all = OWN_DATABASE
                .iter()
                .flat_map(|t| DATA.map(|what| format!("{login} {what} {t}")))
                .all(|g| can.contains(&g));
            if all {
                stays.push(told(format!("{login} still has all without owning it")));
            }
        }
        let through_group = Row::Account(FIN);
        if let Some(row) = gone.or(left_group.then_some(&through_group)) {
            let (mut people, gives) = worth(k, &before, row);
            if left_group {
                people = before.group.iter().copied().collect();
            }
            let can = (k.access)(&after, false);
            for who in people {
                let all = gives.iter().all(|g| can.contains(&format!("{who} {g}")));
                if !gives.is_empty() && all {
                    stays.push(told(format!("{who} still has {gives:?} without {row:?}")));
                }
            }
        }
    }
    println!("{:?}: {quiet} of {WORLDS} comparisons pass", k.engine);
    report("more access passed as nothing", grew);
    report("access that stays passed as removed", stays);
    report("a row that was marked and is still there passed", left);
    assert!(quiet > 100, "{:?}: only {quiet} comparisons pass", k.engine);
}

#[test]
fn a_comparison_of_a_wider_sql_server_claims_only_what_it_checked() {
    comparisons(&KINDS[0]);
}

#[test]
fn a_comparison_of_a_wider_postgres_claims_only_what_it_checked() {
    comparisons(&KINDS[1]);
}

#[test]
fn a_comparison_of_a_wider_mysql_claims_only_what_it_checked() {
    comparisons(&KINDS[2]);
}

#[test]
fn a_comparison_of_oracle_claims_only_what_it_checked() {
    comparisons(&KINDS[3]);
}
