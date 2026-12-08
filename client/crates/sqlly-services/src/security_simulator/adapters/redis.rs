use std::collections::BTreeMap;
use std::sync::LazyLock;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sqlly_core::{ConnectionProfile, DatabaseType};
use sqlly_intel::query::safety::redis::quote_argument;
use uuid::Uuid;

use crate::query::QueryExecutor;

use super::{
    CancelToken, ChangeScript, CollectedResultSet, DiscoveryScope, ProbeError, ProbeKind,
    ProbePlan, SecurityAdapter, UnsupportedChange, cell_str, mark_category_complete,
    mark_category_partial, note_discovery_failure, run_discovery_query, validate_no_nul,
};
use crate::security_simulator::core::{
    AccessRequest, CapabilityId, CapabilitySet, CapabilityStatus, DataOutcome, Decision, Effect,
    EngineVersion, Evidence, EvidenceCategory, EvidenceCompleteness, GrantPath, NativeAction,
    NativeId, Outcome, Principal, PrincipalAttributes, PrincipalKind, RedisSelectorRule,
    RejectedPath, Resource, ResourceAttributes, ResourceKind, ScopeId, SecuritySnapshot, SimText,
    VerificationLevel,
};
use crate::security_simulator::scenarios::HypotheticalChange;

pub struct RedisSecurityAdapter {
    database_type: DatabaseType,
}

impl RedisSecurityAdapter {
    pub fn new(database_type: DatabaseType) -> Self {
        Self { database_type }
    }

    fn is_aws_managed(&self) -> bool {
        matches!(
            self.database_type,
            DatabaseType::AmazonElastiCache | DatabaseType::AmazonMemoryDb
        )
    }
}

// ---------------------------------------------------------------------------
// Command catalogue
// ---------------------------------------------------------------------------

/// Where the command → ACL category / key-spec mapping used for evaluation came from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RedisCatalogSource {
    /// The bundled Redis 8.0 / Valkey 8.1 table (the server's own catalogue was unavailable).
    #[default]
    Static,
    /// `COMMAND INFO` from the server: categories, key specs and subcommands.
    CommandInfo,
    /// `ACL CAT` per category from the server; key specs come from the bundled table.
    AclCat,
}

/// One command or `container|subcommand` as the server describes it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedisCommandInfo {
    /// ACL categories without the leading `@`, lowercase.
    pub categories: Vec<String>,
    /// Flags of each key spec (`RW`, `ACCESS`, `UPDATE`, ...), uppercase.
    pub key_specs: Vec<Vec<String>>,
    /// Argument count including the command (negative = at least that many).
    #[serde(default)]
    pub arity: i64,
    /// Legacy first/last/step key positions (`0,0,0` when the command takes no keys).
    pub first_key: i64,
    pub last_key: i64,
    pub key_step: i64,
}

/// Redis facts captured at discovery that the evaluator needs beyond the ACL rules themselves.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedisSecurityConfig {
    pub catalog_source: RedisCatalogSource,
    /// Server commands (lowercase `get`, `config|get`) whose categories or key specs differ from
    /// the bundled table, or that it lacks; everything else resolves through the bundled table.
    pub commands: BTreeMap<String, RedisCommandInfo>,
    /// Users whose rules include `nopass` (any password authenticates them).
    pub nopass_users: Vec<String>,
    /// `aclfile` from `CONFIG GET`, when readable; `Some("")` means users live in redis.conf.
    pub acl_file: Option<String>,
}

static STATIC_COMMANDS: LazyLock<BTreeMap<String, RedisCommandInfo>> =
    LazyLock::new(|| parse_command_table(include_str!("redis_command_table.txt")));

fn parse_command_table(text: &str) -> BTreeMap<String, RedisCommandInfo> {
    let mut out = BTreeMap::new();
    for line in text.lines() {
        if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        let mut cols = line.split('\t');
        let (Some(name), Some(cats), Some(pos)) = (cols.next(), cols.next(), cols.next()) else {
            continue;
        };
        let specs = cols.next().unwrap_or("");
        let mut nums = pos.split(',').map(|n| n.trim().parse::<i64>().unwrap_or(0));
        out.insert(
            name.to_string(),
            RedisCommandInfo {
                categories: cats.split_whitespace().map(str::to_string).collect(),
                key_specs: specs
                    .split(';')
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| s.split_whitespace().map(str::to_string).collect())
                    .collect(),
                arity: nums.next().unwrap_or(0),
                first_key: nums.next().unwrap_or(0),
                last_key: nums.next().unwrap_or(0),
                key_step: nums.next().unwrap_or(0),
            },
        );
    }
    out
}

/// The command table in force for a snapshot: the bundled table overlaid with what discovery
/// found to differ on the server.
#[derive(Debug, Clone, Copy)]
pub struct CommandTable<'a> {
    live: Option<&'a BTreeMap<String, RedisCommandInfo>>,
}

impl<'a> CommandTable<'a> {
    pub fn for_snapshot(snapshot: &'a SecuritySnapshot) -> Self {
        Self {
            live: snapshot.config.redis.as_ref().map(|c| &c.commands),
        }
    }

    #[cfg(test)]
    fn with_overrides(live: &'a BTreeMap<String, RedisCommandInfo>) -> Self {
        Self { live: Some(live) }
    }

    pub fn get(&self, name: &str) -> Option<&'a RedisCommandInfo> {
        self.live
            .and_then(|m| m.get(name))
            .or_else(|| STATIC_COMMANDS.get(name))
    }

    pub fn contains(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    fn is_container(&self, base: &str) -> bool {
        self.live.is_some_and(|m| map_has_container(m, base))
            || map_has_container(&STATIC_COMMANDS, base)
    }
}

/// Entries of a server catalogue that differ from (or are missing in) the bundled table; only
/// these are stored in the snapshot.
fn diff_from_static(
    full: BTreeMap<String, RedisCommandInfo>,
) -> BTreeMap<String, RedisCommandInfo> {
    full.into_iter()
        .filter(|(k, v)| STATIC_COMMANDS.get(k) != Some(v))
        .collect()
}

/// The bundled Redis 8 / Valkey 8 table.
pub fn static_command_table() -> &'static BTreeMap<String, RedisCommandInfo> {
    &STATIC_COMMANDS
}

fn map_has_container(table: &BTreeMap<String, RedisCommandInfo>, base: &str) -> bool {
    let prefix = format!("{base}|");
    table
        .range(prefix.clone()..)
        .next()
        .is_some_and(|(k, _)| k.starts_with(&prefix))
}

/// Parses one `COMMAND INFO` entry (as the JSON the Redis driver renders nested replies to)
/// including its subcommands. Key specs arrive as maps (RESP3) or flat pairs (RESP2).
fn parse_command_info_json(
    value: &serde_json::Value,
    out: &mut BTreeMap<String, RedisCommandInfo>,
) {
    let Some(arr) = value.as_array() else {
        return;
    };
    let Some(name) = arr.first().and_then(|v| v.as_str()) else {
        return;
    };
    let num = |i: usize| arr.get(i).and_then(|v| v.as_i64()).unwrap_or(0);
    let categories = arr
        .get(6)
        .and_then(|v| v.as_array())
        .map(|cats| {
            cats.iter()
                .filter_map(|c| c.as_str())
                .map(|c| c.trim_start_matches('@').to_ascii_lowercase())
                .collect()
        })
        .unwrap_or_default();
    let mut key_specs = Vec::new();
    if let Some(specs) = arr.get(8).and_then(|v| v.as_array()) {
        for spec in specs {
            let flags = match spec {
                serde_json::Value::Object(map) => map.get("flags").cloned(),
                serde_json::Value::Array(flat) => flat
                    .chunks(2)
                    .find(|pair| pair.first().and_then(|k| k.as_str()) == Some("flags"))
                    .and_then(|pair| pair.get(1).cloned()),
                _ => None,
            };
            let flags = flags
                .and_then(|f| f.as_array().cloned())
                .unwrap_or_default()
                .iter()
                .filter_map(|f| f.as_str())
                .map(|f| f.to_ascii_uppercase())
                .collect();
            key_specs.push(flags);
        }
    }
    out.insert(
        name.to_ascii_lowercase(),
        RedisCommandInfo {
            categories,
            key_specs,
            arity: num(1),
            first_key: num(3),
            last_key: num(4),
            key_step: num(5),
        },
    );
    if let Some(subs) = arr.get(9).and_then(|v| v.as_array()) {
        for sub in subs {
            parse_command_info_json(sub, out);
        }
    }
}

// ---------------------------------------------------------------------------
// ACL rule parsing (applied in order, exactly as ACL SETUSER does)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct SelectorState {
    /// Command rules in order; `+@all` / `-@all` discard everything before them.
    commands: Vec<String>,
    rw_keys: Vec<String>,
    read_keys: Vec<String>,
    write_keys: Vec<String>,
    channels: Vec<String>,
}

impl SelectorState {
    fn from_root(attrs: &PrincipalAttributes) -> Self {
        Self {
            commands: attrs.redis_commands.clone(),
            rw_keys: attrs.redis_key_patterns.clone(),
            read_keys: attrs.redis_read_key_patterns.clone(),
            write_keys: attrs.redis_write_key_patterns.clone(),
            channels: attrs.redis_channel_patterns.clone(),
        }
    }

    fn from_rule(rule: &RedisSelectorRule) -> Self {
        Self {
            commands: rule.commands.clone(),
            rw_keys: rule.key_patterns.clone(),
            read_keys: rule.read_key_patterns.clone(),
            write_keys: rule.write_key_patterns.clone(),
            channels: rule.channel_patterns.clone(),
        }
    }

    fn into_rule(self) -> RedisSelectorRule {
        RedisSelectorRule {
            commands: self.commands,
            key_patterns: self.rw_keys,
            read_key_patterns: self.read_keys,
            write_key_patterns: self.write_keys,
            channel_patterns: self.channels,
        }
    }

    fn reset_keys(&mut self) {
        self.rw_keys.clear();
        self.read_keys.clear();
        self.write_keys.clear();
    }

    fn all_keys(&self) -> bool {
        self.rw_keys.iter().any(|k| k == "*")
    }

    /// Adds a key pattern with read and/or write permission, merging with an existing pattern of
    /// the same text the way Redis does (`%R~x %W~x` describes back as `~x`).
    fn add_key(&mut self, pattern: &str, read: bool, write: bool) {
        if self.all_keys() {
            // Redis rejects patterns after allkeys; the existing grant already covers them.
            return;
        }
        if read && write && pattern == "*" {
            self.reset_keys();
            self.rw_keys.push("*".to_string());
            return;
        }
        if self.rw_keys.iter().any(|k| k == pattern) {
            return;
        }
        let had_read = self.read_keys.iter().any(|k| k == pattern);
        let had_write = self.write_keys.iter().any(|k| k == pattern);
        let read = read || had_read;
        let write = write || had_write;
        if read && write {
            self.read_keys.retain(|k| k != pattern);
            self.write_keys.retain(|k| k != pattern);
            self.rw_keys.push(pattern.to_string());
        } else if read && !had_read {
            self.read_keys.push(pattern.to_string());
        } else if write && !had_write {
            self.write_keys.push(pattern.to_string());
        }
    }

    fn add_channel(&mut self, pattern: &str) {
        if self.channels.iter().any(|c| c == "*") {
            return;
        }
        if pattern == "*" {
            self.channels = vec!["*".to_string()];
        } else if !self.channels.iter().any(|c| c == pattern) {
            self.channels.push(pattern.to_string());
        }
    }

    fn add_command_rule(&mut self, rule: &str) {
        let rule = rule.to_ascii_lowercase();
        if rule[1..] == *"@all" {
            self.commands.clear();
        }
        self.commands.push(rule);
    }

    /// Applies one selector-level rule; returns false for tokens that are not selector rules.
    fn apply(&mut self, tok: &str) -> bool {
        let low = tok.to_ascii_lowercase();
        match low.as_str() {
            "allkeys" => {
                self.reset_keys();
                self.rw_keys.push("*".to_string());
            }
            "resetkeys" => self.reset_keys(),
            "allchannels" => self.channels = vec!["*".to_string()],
            "resetchannels" => self.channels.clear(),
            "allcommands" => self.add_command_rule("+@all"),
            "nocommands" => self.add_command_rule("-@all"),
            _ => {
                if let Some(pat) = tok.strip_prefix('~') {
                    self.add_key(pat, true, true);
                } else if let Some(rest) = tok.strip_prefix('%') {
                    let Some((flags, pat)) = rest.split_once('~') else {
                        return false;
                    };
                    let mut read = false;
                    let mut write = false;
                    for f in flags.chars() {
                        match f.to_ascii_uppercase() {
                            'R' => read = true,
                            'W' => write = true,
                            _ => return false,
                        }
                    }
                    if !read && !write {
                        return false;
                    }
                    self.add_key(pat, read, write);
                } else if let Some(pat) = tok.strip_prefix('&') {
                    self.add_channel(pat);
                } else if (tok.starts_with('+') || tok.starts_with('-')) && tok.len() > 1 {
                    self.add_command_rule(tok);
                } else {
                    return false;
                }
            }
        }
        true
    }
}

/// Root-level parse result for one ACL user line.
#[derive(Debug, Clone, Default)]
struct UserState {
    root: SelectorState,
    selectors: Vec<SelectorState>,
    enabled: bool,
    nopass: bool,
}

impl UserState {
    fn apply(&mut self, tok: &str) {
        let low = tok.to_ascii_lowercase();
        match low.as_str() {
            "on" => self.enabled = true,
            "off" => self.enabled = false,
            "nopass" => self.nopass = true,
            "resetpass" => self.nopass = false,
            "clearselectors" => self.selectors.clear(),
            "reset" => {
                // reset = resetpass resetkeys resetchannels off clearselectors -@all
                *self = UserState::default();
                self.root.commands.push("-@all".to_string());
            }
            "sanitize-payload" | "skip-sanitize-payload" => {}
            _ => {
                if tok.starts_with('>') || tok.starts_with('#') {
                    // A password (cleartext or hash) is never kept; it does end nopass.
                    self.nopass = false;
                } else if tok.starts_with('<') || tok.starts_with('!') {
                    // Password removal; nothing to model.
                } else if tok.starts_with('(') && tok.ends_with(')') && tok.len() >= 2 {
                    let mut sel = SelectorState::default();
                    for st in tok[1..tok.len() - 1].split_whitespace() {
                        sel.apply(st);
                    }
                    self.selectors.push(sel);
                } else {
                    self.root.apply(tok);
                }
            }
        }
    }
}

/// Parses a single `ACL LIST` line (`user alice on #hash ~tenant_a:* +@read -flushall`)
/// while stripping password hashes immediately so `#<sha256>` never enters snapshot state.
pub fn parse_redis_acl_line(line: &str, scope: &ScopeId) -> Option<Principal> {
    parse_redis_acl_line_detailed(line, scope).map(|(p, _)| p)
}

/// [`parse_redis_acl_line`] plus whether the user is `nopass`.
fn parse_redis_acl_line_detailed(line: &str, scope: &ScopeId) -> Option<(Principal, bool)> {
    let mut tokens = split_acl_tokens(line).into_iter();
    if !tokens.next()?.eq_ignore_ascii_case("user") {
        return None;
    }
    let username = tokens.next()?;
    let mut state = UserState::default();
    for tok in tokens {
        state.apply(&tok);
    }
    let root = state.root;
    let is_superuser = root.commands.first().is_some_and(|c| c == "+@all")
        && root.commands.iter().all(|c| c.starts_with('+'))
        && root.all_keys();
    let attrs = PrincipalAttributes {
        can_login: true,
        is_disabled: !state.enabled,
        inherit_privileges: true,
        is_superuser,
        redis_commands: root.commands,
        redis_key_patterns: root.rw_keys,
        redis_read_key_patterns: root.read_keys,
        redis_write_key_patterns: root.write_keys,
        redis_channel_patterns: root.channels,
        redis_selectors: state
            .selectors
            .into_iter()
            .map(SelectorState::into_rule)
            .collect(),
        ..Default::default()
    };
    Some((
        Principal {
            id: NativeId::new(&username),
            display_name: username,
            kind: PrincipalKind::RedisAclUser,
            scope: scope.clone(),
            attributes: attrs,
            provenance: None,
        },
        state.nopass,
    ))
}

fn split_acl_tokens(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut depth = 0usize;
    for ch in line.chars() {
        if ch == '(' && cur.is_empty() && depth == 0 {
            depth = 1;
            cur.push(ch);
        } else if ch == ')' && depth == 1 {
            depth = 0;
            cur.push(ch);
        } else if ch.is_whitespace() && depth == 0 {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(ch);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

// ---------------------------------------------------------------------------
// Evaluation
// ---------------------------------------------------------------------------

/// The command a request names, resolved against the command table.
#[derive(Debug, Clone)]
struct CommandTarget {
    /// Lowercase command name.
    base: String,
    /// `base|sub` when `base` is a container command, else `base`.
    name: String,
    /// The subcommand of a container command.
    sub: Option<String>,
    /// The first argument of a plain command (`SELECT 0` → `0`), for `+select|0` rules.
    first_arg: Option<String>,
    /// Remaining arguments as written (used for argument-dependent key flags like `SET ... GET`).
    args: Vec<String>,
    known: bool,
}

fn resolve_target(action: &str, table: CommandTable<'_>) -> CommandTarget {
    let mut words = action
        .split(|c: char| c.is_whitespace() || c == '|')
        .filter(|w| !w.is_empty());
    let base = words.next().unwrap_or("").to_ascii_lowercase();
    let args: Vec<String> = words.map(str::to_string).collect();
    let container = table.is_container(&base);
    if container && let Some(sub) = args.first() {
        let sub = sub.to_ascii_lowercase();
        let name = format!("{base}|{sub}");
        let known = table.contains(&name);
        return CommandTarget {
            base,
            name,
            sub: Some(sub),
            first_arg: None,
            args: args[1..].to_vec(),
            known,
        };
    }
    let known = table.contains(&base);
    CommandTarget {
        name: base.clone(),
        base,
        sub: None,
        first_arg: args.first().cloned(),
        args,
        known,
    }
}

/// Evaluates ordered command rules for one target; returns (allowed, deciding rule).
fn command_allowed_by_rules(
    rules: &[String],
    target: &CommandTarget,
    table: CommandTable<'_>,
) -> (bool, Option<String>) {
    let categories: &[String] = table
        .get(&target.name)
        .map(|i| i.categories.as_slice())
        .unwrap_or(&[]);
    let mut allowed = false;
    let mut winning: Option<String> = None;
    let mut first_arg_rule: Option<String> = None;
    for rule in rules {
        let Some(sign) = rule.chars().next() else {
            continue;
        };
        let plus = sign == '+';
        let body = rule[1..].to_ascii_lowercase();
        if body == "@all" || body == "*" {
            allowed = plus;
            first_arg_rule = None;
            winning = Some(rule.clone());
            continue;
        }
        if let Some(cat) = body.strip_prefix('@') {
            if categories.iter().any(|c| c == cat) {
                allowed = plus;
                first_arg_rule = None;
                winning = Some(rule.clone());
            }
            continue;
        }
        if let Some((cmd, arg)) = body.split_once('|') {
            if cmd != target.base {
                continue;
            }
            match &target.sub {
                Some(sub) => {
                    if sub == arg {
                        allowed = plus;
                        winning = Some(rule.clone());
                    }
                }
                None => {
                    // First-argument rule on a plain command (`+select|0`); Redis only allows `+`.
                    if plus
                        && target
                            .first_arg
                            .as_deref()
                            .is_some_and(|a| a.eq_ignore_ascii_case(arg))
                    {
                        first_arg_rule = Some(rule.clone());
                    }
                }
            }
            continue;
        }
        if body == target.base {
            allowed = plus;
            first_arg_rule = None;
            winning = Some(rule.clone());
        }
    }
    if allowed {
        (true, winning)
    } else if let Some(rule) = first_arg_rule {
        (true, Some(rule))
    } else {
        (false, winning)
    }
}

/// What a key or channel check needs for this command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetNeed {
    /// The command takes no keys or channels.
    None,
    /// A key; `read` / `write` are the permission flags its key specs demand.
    Key { read: bool, write: bool },
    /// A Pub/Sub channel; `literal` for PSUBSCRIBE patterns, which must equal a granted pattern.
    Channel { literal: bool },
}

fn target_need(target: &CommandTarget, table: CommandTable<'_>) -> TargetNeed {
    match target.base.as_str() {
        "publish" | "spublish" | "subscribe" | "ssubscribe" => {
            return TargetNeed::Channel { literal: false };
        }
        "psubscribe" => return TargetNeed::Channel { literal: true },
        _ => {}
    }
    let Some(info) = table.get(&target.name) else {
        return TargetNeed::Key {
            read: true,
            write: true,
        };
    };
    if info.key_specs.is_empty() {
        return if info.first_key > 0 {
            TargetNeed::Key {
                read: true,
                write: true,
            }
        } else {
            TargetNeed::None
        };
    }
    let mut read = false;
    let mut write = false;
    for spec in &info.key_specs {
        let has = |f: &str| spec.iter().any(|s| s == f);
        let mut access = has("ACCESS");
        if has("VARIABLE_FLAGS") {
            match target.base.as_str() {
                // SET only reads the old value with its GET option.
                "set" => access = target.args.iter().any(|a| a.eq_ignore_ascii_case("GET")),
                // BITFIELD with only GET operations is a pure read.
                "bitfield" => {
                    let ops: Vec<&String> = target
                        .args
                        .iter()
                        .filter(|a| {
                            matches!(
                                a.to_ascii_uppercase().as_str(),
                                "GET" | "SET" | "INCRBY" | "OVERFLOW"
                            )
                        })
                        .collect();
                    if !ops.is_empty() && ops.iter().all(|a| a.eq_ignore_ascii_case("GET")) {
                        read = true;
                        continue;
                    }
                }
                _ => {}
            }
        }
        read |= access;
        write |= has("INSERT") || has("UPDATE") || has("DELETE");
    }
    TargetNeed::Key { read, write }
}

fn key_allowed_by_patterns(
    sel: &SelectorState,
    key: &str,
    need_read: bool,
    need_write: bool,
) -> (bool, Option<String>) {
    for pat in &sel.rw_keys {
        if redis_glob_match(pat, key) {
            return (true, Some(format!("~{pat}")));
        }
    }
    if !need_write {
        for pat in &sel.read_keys {
            if redis_glob_match(pat, key) {
                return (true, Some(format!("%R~{pat}")));
            }
        }
    }
    if !need_read {
        for pat in &sel.write_keys {
            if redis_glob_match(pat, key) {
                return (true, Some(format!("%W~{pat}")));
            }
        }
    }
    (false, None)
}

fn channel_allowed(sel: &SelectorState, channel: &str, literal: bool) -> (bool, Option<String>) {
    for pat in &sel.channels {
        let ok = pat == "*"
            || if literal {
                pat == channel
            } else {
                redis_glob_match(pat, channel)
            };
        if ok {
            return (true, Some(format!("&{pat}")));
        }
    }
    (false, None)
}

/// Redis `stringmatchlen` (case-sensitive, byte-wise): `*`, `?`, `[...]` with `^` negation and
/// `a-z` ranges, and `\` escapes.
pub fn redis_glob_match(pattern: &str, text: &str) -> bool {
    let mut skip_longer = false;
    glob_impl(pattern.as_bytes(), text.as_bytes(), &mut skip_longer, 0)
}

fn glob_impl(mut p: &[u8], mut s: &[u8], skip_longer: &mut bool, nesting: usize) -> bool {
    if nesting > 1000 {
        return false;
    }
    while !p.is_empty() && !s.is_empty() {
        match p[0] {
            b'*' => {
                while p.len() > 1 && p[1] == b'*' {
                    p = &p[1..];
                }
                if p.len() == 1 {
                    return true;
                }
                while !s.is_empty() {
                    if glob_impl(&p[1..], s, skip_longer, nesting + 1) {
                        return true;
                    }
                    if *skip_longer {
                        return false;
                    }
                    s = &s[1..];
                }
                *skip_longer = true;
                return false;
            }
            b'?' => {
                s = &s[1..];
            }
            b'[' => {
                p = &p[1..];
                let not = p.first() == Some(&b'^');
                if not {
                    p = &p[1..];
                }
                let mut matched = false;
                loop {
                    if p.first() == Some(&b'\\') && p.len() >= 2 {
                        p = &p[1..];
                        if p[0] == s[0] {
                            matched = true;
                        }
                    } else if p.first() == Some(&b']') {
                        break;
                    } else if p.is_empty() {
                        // Unterminated class: Redis treats the end of pattern as `]`.
                        break;
                    } else if p.len() >= 3 && p[1] == b'-' {
                        let (mut start, mut end) = (p[0], p[2]);
                        if start > end {
                            std::mem::swap(&mut start, &mut end);
                        }
                        if s[0] >= start && s[0] <= end {
                            matched = true;
                        }
                        p = &p[2..];
                    } else if p[0] == s[0] {
                        matched = true;
                    }
                    p = &p[1..];
                }
                if not {
                    matched = !matched;
                }
                if !matched {
                    return false;
                }
                s = &s[1..];
                if p.is_empty() {
                    // Consumed by an unterminated class.
                    return s.is_empty();
                }
            }
            b'\\' => {
                if p.len() >= 2 {
                    p = &p[1..];
                }
                if p[0] != s[0] {
                    return false;
                }
                s = &s[1..];
            }
            c => {
                if c != s[0] {
                    return false;
                }
                s = &s[1..];
            }
        }
        p = &p[1..];
        if s.is_empty() {
            while p.first() == Some(&b'*') {
                p = &p[1..];
            }
            break;
        }
    }
    p.is_empty() && s.is_empty()
}

/// The object of a request: `key:<name>`, `channel:<name>`, `command:<name>` (no key), or a bare
/// key name.
fn request_object(resource: &str) -> (&'static str, &str) {
    if let Some(k) = resource.strip_prefix("key:") {
        ("key", k)
    } else if let Some(c) = resource.strip_prefix("channel:") {
        ("channel", c)
    } else if let Some(c) = resource.strip_prefix("command:") {
        ("command", c)
    } else {
        ("key", resource)
    }
}

struct SelectorVerdict {
    command_ok: bool,
    command_rule: Option<String>,
    object_ok: bool,
    object_rule: Option<String>,
}

fn check_selector(
    sel: &SelectorState,
    target: &CommandTarget,
    need: TargetNeed,
    object: &str,
    table: CommandTable<'_>,
) -> SelectorVerdict {
    let (command_ok, command_rule) = command_allowed_by_rules(&sel.commands, target, table);
    let (object_ok, object_rule) = match need {
        TargetNeed::None => (true, Some("(no keys)".to_string())),
        TargetNeed::Key { read, write } => key_allowed_by_patterns(sel, object, read, write),
        TargetNeed::Channel { literal } => channel_allowed(sel, object, literal),
    };
    SelectorVerdict {
        command_ok,
        command_rule,
        object_ok,
        object_rule,
    }
}

fn pattern_summary(sel: &SelectorState, need: TargetNeed) -> String {
    let parts: Vec<String> = match need {
        TargetNeed::Channel { .. } => sel.channels.iter().map(|c| format!("&{c}")).collect(),
        _ => sel
            .rw_keys
            .iter()
            .map(|p| format!("~{p}"))
            .chain(sel.read_keys.iter().map(|p| format!("%R~{p}")))
            .chain(sel.write_keys.iter().map(|p| format!("%W~{p}")))
            .collect(),
    };
    if parts.is_empty() {
        match need {
            TargetNeed::Channel { .. } => "resetchannels (no channel patterns granted)".to_string(),
            _ => "resetkeys (no key patterns granted)".to_string(),
        }
    } else {
        parts.join(" ")
    }
}

fn need_text(need: TargetNeed) -> &'static str {
    match need {
        TargetNeed::Key {
            read: true,
            write: true,
        } => " (needs read and write)",
        TargetNeed::Key {
            read: true,
            write: false,
        } => " (needs read)",
        TargetNeed::Key {
            read: false,
            write: true,
        } => " (needs write)",
        _ => "",
    }
}

fn base_decision(request: &AccessRequest, outcome: Outcome) -> Decision {
    let (row, write) = match outcome {
        Outcome::Allowed => (DataOutcome::FullRows, DataOutcome::FullRows),
        Outcome::Denied => (DataOutcome::NoRows, DataOutcome::NoRows),
        _ => (DataOutcome::Unknown, DataOutcome::Unknown),
    };
    Decision {
        column: None,
        authorization: outcome,
        row_access: row,
        column_access: DataOutcome::NotApplicable,
        write_check_access: write,
        active_roles: vec![request.principal.clone()],
        ..Decision::unknown(request)
    }
}

/// Splits a request action into the separate arguments `ACL DRYRUN` expects (`client|list` and
/// `CLIENT LIST` both become `CLIENT LIST`).
fn action_words(action: &str) -> Vec<String> {
    action
        .split(|c: char| c.is_whitespace() || c == '|')
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

/// Commands and the keys / channels a Redis command line touches, for the query inspector:
/// `(action, resource)` pairs where the resource is `key:<k>`, `channel:<c>` or `command:<name>`.
pub fn redis_command_operations(
    snapshot: &SecuritySnapshot,
    args: &[String],
) -> Vec<(String, String)> {
    let Some(first) = args.first() else {
        return Vec::new();
    };
    let table = CommandTable::for_snapshot(snapshot);
    let base = first.to_ascii_lowercase();
    let (name, action, rest) = if table.is_container(&base) && args.len() > 1 {
        let sub = args[1].to_ascii_lowercase();
        (
            format!("{base}|{sub}"),
            format!(
                "{} {}",
                first.to_ascii_uppercase(),
                args[1].to_ascii_uppercase()
            ),
            1usize,
        )
    } else {
        (base.clone(), first.to_ascii_uppercase(), 0usize)
    };
    let target = CommandTarget {
        base: base.clone(),
        name: name.clone(),
        sub: None,
        first_arg: None,
        args: args[1 + rest..].to_vec(),
        known: true,
    };
    let mut out = Vec::new();
    match target_need(&target, table) {
        TargetNeed::Channel { .. } => {
            let channels: Vec<&String> = if matches!(base.as_str(), "publish" | "spublish") {
                args.get(1).into_iter().collect()
            } else {
                args.iter().skip(1).collect()
            };
            for ch in channels {
                out.push((action.clone(), format!("channel:{ch}")));
            }
        }
        TargetNeed::None => out.push((action.clone(), format!("command:{name}"))),
        TargetNeed::Key { .. } => {
            let info = table.get(&name);
            let (first_key, last_key, step) = info
                .map(|i| (i.first_key, i.last_key, i.key_step.max(1)))
                .unwrap_or((1, 1, 1));
            if first_key <= 0 {
                // Keys located by a count argument: `EVAL script numkeys k1..` / `FCALL fn numkeys
                // k1..`, otherwise `LMPOP numkeys k1..`-style with the count first.
                let count_at = if matches!(
                    base.as_str(),
                    "eval" | "evalsha" | "eval_ro" | "evalsha_ro" | "fcall" | "fcall_ro"
                ) {
                    2
                } else {
                    1
                };
                if let Some(n) = args.get(count_at).and_then(|n| n.parse::<usize>().ok()) {
                    for k in args.iter().skip(count_at + 1).take(n) {
                        out.push((action.clone(), format!("key:{k}")));
                    }
                }
                if out.is_empty() {
                    out.push((action.clone(), format!("command:{name}")));
                }
            } else {
                // Positions count from argv[0], subcommand included (`OBJECT ENCODING key` = 2).
                let last = if last_key < 0 {
                    args.len() as i64 + last_key
                } else {
                    last_key
                };
                let mut i = first_key;
                while i <= last && (i as usize) < args.len() {
                    out.push((action.clone(), format!("key:{}", args[i as usize])));
                    i += step;
                }
            }
        }
    }
    out
}

fn value_column(rs: &CollectedResultSet) -> usize {
    rs.columns
        .iter()
        .position(|c| c.name.eq_ignore_ascii_case("value"))
        .unwrap_or_else(|| rs.columns.len().saturating_sub(1))
}

fn validate_command_rule_body(action: &str) -> Result<String, UnsupportedChange> {
    let words = action_words(action);
    let reject = || UnsupportedChange {
        reason: sim_text!(
            "services.security_simulator.redis.unsupported.not_redis_command_command_subcommand_category",
            "'{action}' is not a Redis command, command|subcommand, or @category name; refusing to build an ACL rule from it.",
            action = action
        ),
    };
    let ident_ok = |w: &str, allow_dot: bool| {
        !w.is_empty()
            && w.bytes().all(|b| {
                b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || (allow_dot && b == b'.')
            })
    };
    if action.chars().any(|c| c.is_control()) {
        return Err(reject());
    }
    match words.as_slice() {
        [one] if one.starts_with('@') => {
            let cat = &one[1..];
            if cat.bytes().all(|b| b.is_ascii_alphanumeric()) && !cat.is_empty() {
                Ok(format!("@{}", cat.to_ascii_lowercase()))
            } else {
                Err(reject())
            }
        }
        [cmd] if ident_ok(cmd, true) && cmd.as_bytes()[0].is_ascii_alphabetic() => {
            Ok(cmd.to_ascii_lowercase())
        }
        [cmd, sub] if ident_ok(cmd, true) && ident_ok(sub, false) => Ok(format!(
            "{}|{}",
            cmd.to_ascii_lowercase(),
            sub.to_ascii_lowercase()
        )),
        _ => Err(reject()),
    }
}

/// What [`validate_acl_text`] checks, for its refusal message.
#[derive(Clone, Copy)]
enum AclText {
    UserName,
    Pattern,
}

fn validate_acl_text(what: AclText, val: &str) -> Result<(), UnsupportedChange> {
    if val.is_empty() || val.chars().any(|c| c.is_control()) {
        return Err(UnsupportedChange {
            reason: match what {
                AclText::UserName => sim_text!(
                    "services.security_simulator.redis.unsupported.acl_user_name_empty_or_control",
                    "ACL user name is empty or contains control characters."
                ),
                AclText::Pattern => sim_text!(
                    "services.security_simulator.redis.reason.acl_pattern_empty_or_control",
                    "Key or channel pattern is empty or contains control characters."
                ),
            },
        });
    }
    Ok(())
}

#[async_trait]
impl SecurityAdapter for RedisSecurityAdapter {
    fn database_type(&self) -> DatabaseType {
        self.database_type
    }

    fn adapter_name(&self) -> &'static str {
        "redis"
    }

    fn capabilities(&self, version: &EngineVersion) -> CapabilitySet {
        let mut caps = CapabilitySet::new(self.database_type, "redis");
        let is_redis7 = version.major.unwrap_or(7) >= 7;
        let managed = self.is_aws_managed();

        caps.set(
            CapabilityId::PrincipalInventory,
            if managed {
                CapabilityStatus::Partial
            } else {
                CapabilityStatus::Supported
            },
            if managed {
                sim_text!(
                    "services.security_simulator.redis.capability.amazon_elasticache_memorydb_manages_acl_users",
                    "Amazon ElastiCache / MemoryDB manages ACL users and IAM auth externally via AWS APIs."
                )
            } else {
                sim_text!(
                    "services.security_simulator.redis.capability.discovers_acl_users_via_acl_list",
                    "Discovers ACL users via ACL LIST while stripping password hashes on ingestion."
                )
            },
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::RoleGraph,
            CapabilityStatus::Unsupported,
            sim_text!(
                "services.security_simulator.redis.capability.redis_acls_attach_command_categories_selectors",
                "Redis ACLs attach command categories, selectors, and key patterns directly to users rather than SQL roles."
            ),
            VerificationLevel::Unavailable,
        )
        .set(
            CapabilityId::ExplicitDenial,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.redis.capability.evaluates_command_command_category_category_command",
                "Evaluates +command / -command, +@category / -@category, command|subcommand and first-argument rules in order, with categories from the server's COMMAND INFO (or the bundled Redis 8 / Valkey 8 table)."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::ColumnGrants,
            CapabilityStatus::Unsupported,
            sim_text!(
                "services.security_simulator.redis.capability.redis_keys_untyped_structured_values_without",
                "Redis keys are untyped/structured values without SQL column grants."
            ),
            VerificationLevel::Unavailable,
        )
        .set(
            CapabilityId::RoleActivation,
            CapabilityStatus::Unsupported,
            sim_text!(
                "services.security_simulator.redis.capability.redis_7_selectors_apply_simultaneously_via",
                "Redis 7 selectors apply simultaneously via OR rather than session role switching."
            ),
            VerificationLevel::Unavailable,
        )
        .set(
            CapabilityId::RowPolicyDiscovery,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.redis.capability.models_key_glob_patterns_pattern_r",
                "Models key glob patterns (~pattern, %R~pattern, %W~pattern) and pub/sub channel patterns (&pattern)."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::RowEvaluation,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.redis.capability.evaluates_key_pattern_matching_separately_command",
                "Evaluates key-pattern matching separately from command authorization, using each command's key specs."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::WritePredicateEvaluation,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.redis.capability.evaluates_redis_7_w_write_key",
                "Evaluates Redis 7 %W~ write key patterns vs %R~ read key patterns from key-spec access/update flags."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::Masks,
            CapabilityStatus::Unsupported,
            sim_text!(
                "services.security_simulator.redis.capability.redis_no_server_side_value_masking",
                "Redis has no server-side value masking."
            ),
            VerificationLevel::Unavailable,
        )
        .set(
            CapabilityId::NativePermissionCheck,
            if is_redis7 {
                CapabilityStatus::Supported
            } else {
                CapabilityStatus::Unsupported
            },
            sim_text!(
                "services.security_simulator.redis.capability.supports_acl_dryrun_user_command_key",
                "Supports ACL DRYRUN <user> <command> <key> on Redis 7.0+ and Valkey."
            ),
            VerificationLevel::NativePermissionFunction,
        )
        .set(
            CapabilityId::Impersonation,
            CapabilityStatus::Unsupported,
            sim_text!(
                "services.security_simulator.redis.capability.auth_switches_user_credentials_use_acl",
                "AUTH switches user only with credentials; use ACL DRYRUN for credential-free verification."
            ),
            VerificationLevel::Unavailable,
        )
        .set(
            CapabilityId::DelegatedExecution,
            CapabilityStatus::Partial,
            sim_text!(
                "services.security_simulator.redis.capability.lua_scripts_functions_execute_under_caller",
                "Lua scripts / functions execute under caller's ACL rules."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::FutureGrants,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.redis.capability.key_glob_patterns_prefix_apply_automatically",
                "Key glob patterns (~prefix:*) apply automatically to future keys matching the prefix."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::ExternalIam,
            if managed {
                CapabilityStatus::Partial
            } else {
                CapabilityStatus::Unavailable
            },
            sim_text!(
                "services.security_simulator.redis.capability.aws_iam_authentication_elasticache_memorydb_evaluated",
                "AWS IAM authentication for ElastiCache/MemoryDB is evaluated outside Redis ACL LIST."
            ),
            VerificationLevel::Unavailable,
        )
        .set(
            CapabilityId::EffectiveAccessExplanation,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.redis.capability.distinguishes_permitted_command_disallowed_key_pattern",
                "Distinguishes permitted command with disallowed key pattern from disallowed command."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::WhatIfSimulation,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.redis.capability.simulates_acl_setuser_command_key_command",
                "Simulates ACL SETUSER +command ~key / -command changes."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::PolicyDiff,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.redis.capability.compares_acl_users_snapshots",
                "Compares ACL users and snapshots."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::Audit,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.redis.capability.never_stores_exports_sha256_password_hashes",
                "Never stores or exports #sha256 password hashes."
            ),
            VerificationLevel::StaticInferred,
        );
        caps
    }

    fn default_matrix_actions(&self) -> Vec<NativeAction> {
        vec![
            NativeAction::new("GET"),
            NativeAction::new("SET"),
            NativeAction::new("HGETALL"),
            NativeAction::new("DEL"),
            NativeAction::new("FLUSHDB"),
        ]
    }

    async fn discover(
        &self,
        executor: &dyn QueryExecutor,
        profile: &ConnectionProfile,
        scope: &DiscoveryScope,
        cancel: &CancelToken,
    ) -> SecuritySnapshot {
        let now = chrono::Utc::now().to_rfc3339();
        let mut snap = SecuritySnapshot::empty(
            format!("redis-{}", Uuid::new_v4()),
            profile.id.0.to_string(),
            profile.name.clone(),
            self.database_type,
            scope.scope.clone(),
        );
        snap.captured_at_utc = now;
        let mut cfg = RedisSecurityConfig::default();

        if self.is_aws_managed() {
            snap.completeness.insert(
                EvidenceCategory::ExternalIam,
                EvidenceCompleteness::Unavailable {
                    reason: "AWS ElastiCache / MemoryDB IAM user groups are managed via AWS APIs outside the Redis wire session."
                        .to_string(),
                },
            );
        }

        match run_discovery_query(executor, profile, "INFO server", cancel).await {
            Ok(rs) => {
                let lookup = |key: &str| {
                    rs.rows.iter().find_map(|row| {
                        (cell_str(row, 1).as_deref() == Some(key))
                            .then(|| cell_str(row, 2))
                            .flatten()
                    })
                };
                let managed = self.is_aws_managed();
                if let Some(v) = lookup("valkey_version") {
                    snap.engine_version =
                        EngineVersion::parse(v, Some("Valkey".to_string()), managed);
                } else if let Some(v) = lookup("redis_version") {
                    snap.engine_version =
                        EngineVersion::parse(v, Some("Redis".to_string()), managed);
                }
            }
            Err(e) => note_discovery_failure(
                &mut snap,
                EvidenceCategory::SessionContext,
                "INFO server",
                &e,
            ),
        }

        match run_discovery_query(executor, profile, "ACL WHOAMI", cancel).await {
            Ok(rs) => {
                if let Some(row) = rs.rows.first() {
                    snap.collector_identity =
                        cell_str(row, value_column(&rs)).unwrap_or_else(|| "default".to_string());
                }
                mark_category_complete(&mut snap, EvidenceCategory::SessionContext);
            }
            Err(e) => note_discovery_failure(
                &mut snap,
                EvidenceCategory::SessionContext,
                "ACL WHOAMI",
                &e,
            ),
        }

        match run_discovery_query(executor, profile, "ACL LIST", cancel).await {
            Ok(rs) => {
                let col = value_column(&rs);
                for row in &rs.rows {
                    if let Some(line) = cell_str(row, col)
                        && let Some((p, nopass)) = parse_redis_acl_line_detailed(&line, &snap.scope)
                    {
                        if nopass {
                            cfg.nopass_users.push(p.id.0.clone());
                        }
                        let a = &p.attributes;
                        let selector_patterns = a.redis_selectors.iter().flat_map(|s| {
                            s.key_patterns
                                .iter()
                                .chain(&s.read_key_patterns)
                                .chain(&s.write_key_patterns)
                        });
                        for pat in a
                            .redis_key_patterns
                            .iter()
                            .chain(&a.redis_read_key_patterns)
                            .chain(&a.redis_write_key_patterns)
                            .chain(selector_patterns)
                        {
                            let res_id = NativeId::new(format!("key:{pat}"));
                            if snap.resource(&res_id).is_none() {
                                snap.resources.push(Resource {
                                    id: res_id,
                                    display_name: format!("~{pat}"),
                                    kind: ResourceKind::RedisKey,
                                    scope: snap.scope.clone(),
                                    parent: None,
                                    attributes: ResourceAttributes::default(),
                                    provenance: None,
                                });
                            }
                        }
                        for pat in a
                            .redis_channel_patterns
                            .iter()
                            .chain(a.redis_selectors.iter().flat_map(|s| &s.channel_patterns))
                        {
                            let res_id = NativeId::new(format!("channel:{pat}"));
                            if snap.resource(&res_id).is_none() {
                                snap.resources.push(Resource {
                                    id: res_id,
                                    display_name: format!("&{pat}"),
                                    kind: ResourceKind::RedisChannel,
                                    scope: snap.scope.clone(),
                                    parent: None,
                                    attributes: ResourceAttributes::default(),
                                    provenance: None,
                                });
                            }
                        }
                        snap.principals.push(p);
                    }
                }
                mark_category_complete(&mut snap, EvidenceCategory::Principals);
                mark_category_complete(&mut snap, EvidenceCategory::ObjectPermissions);
            }
            Err(e) => {
                snap.partial_errors.push(format!("ACL LIST failed: {e}"));
                snap.completeness.insert(
                    EvidenceCategory::Principals,
                    EvidenceCompleteness::Unavailable { reason: e.clone() },
                );
                snap.completeness.insert(
                    EvidenceCategory::ObjectPermissions,
                    EvidenceCompleteness::Unavailable { reason: e },
                );
            }
        }

        // Command categories and key specs: COMMAND INFO first, then ACL CAT, then the bundled
        // table. Anything short of the server's own catalogue marks permissions Partial.
        match run_discovery_query(executor, profile, "COMMAND INFO", cancel).await {
            Ok(rs) => {
                let col = value_column(&rs);
                let mut full = BTreeMap::new();
                for row in &rs.rows {
                    if let Some(text) = cell_str(row, col)
                        && let Ok(json) = serde_json::from_str::<serde_json::Value>(&text)
                    {
                        parse_command_info_json(&json, &mut full);
                    }
                }
                if !full.is_empty() {
                    cfg.catalog_source = RedisCatalogSource::CommandInfo;
                    cfg.commands = diff_from_static(full);
                }
            }
            Err(e) => snap
                .partial_errors
                .push(format!("COMMAND INFO failed: {e}")),
        }
        if cfg.catalog_source == RedisCatalogSource::Static {
            match self.discover_acl_cat(executor, profile, cancel).await {
                Ok(commands) if !commands.is_empty() => {
                    cfg.commands = diff_from_static(commands);
                    cfg.catalog_source = RedisCatalogSource::AclCat;
                    mark_category_partial(
                        &mut snap,
                        EvidenceCategory::ObjectPermissions,
                        "COMMAND INFO unavailable: ACL categories come from ACL CAT, key specs from the bundled Redis 8 / Valkey 8 table.".to_string(),
                    );
                }
                Ok(_) | Err(_) => {
                    cfg.catalog_source = RedisCatalogSource::Static;
                    mark_category_partial(
                        &mut snap,
                        EvidenceCategory::ObjectPermissions,
                        "COMMAND INFO and ACL CAT unavailable: ACL categories and key specs come from the bundled Redis 8 / Valkey 8 table.".to_string(),
                    );
                }
            }
        }

        match run_discovery_query(executor, profile, "CONFIG GET aclfile", cancel).await {
            Ok(rs) => {
                cfg.acl_file = rs.rows.first().and_then(|row| cell_str(row, 1));
            }
            Err(_) => {
                // CONFIG is @admin; a collector without it simply does not learn the ACL source.
            }
        }

        snap.config.redis = Some(cfg);
        snap
    }

    fn evaluate(&self, snapshot: &SecuritySnapshot, request: &AccessRequest) -> Decision {
        let mut limitations: Vec<SimText> = Vec::new();
        if self.is_aws_managed() {
            limitations.push(
                sim_text!(
                    "services.security_simulator.redis.limitation.aws_iam_user_group_policies_external",
                    "AWS IAM user-group policies are external to Redis ACL metadata; partial evidence applies."
                ),
            );
        }
        let cfg = snapshot.config.redis.as_ref();
        if cfg.is_none_or(|c| c.catalog_source == RedisCatalogSource::Static) {
            limitations.push(
                sim_text!(
                    "services.security_simulator.redis.limitation.acl_categories_key_specs_come_bundled",
                    "ACL categories and key specs come from the bundled Redis 8 / Valkey 8 command table, not this server's COMMAND INFO."
                ),
            );
        }

        let Some(principal) = snapshot.principal(&request.principal) else {
            let mut d = base_decision(request, Outcome::Unknown);
            limitations.push(sim_text!(
                "services.security_simulator.redis.limitation.acl_user_not_found",
                "ACL user '{principal}' not found.",
                principal = request.principal
            ));
            d.limitations = limitations;
            return d;
        };

        if principal.attributes.is_disabled {
            let mut d = base_decision(request, Outcome::Denied);
            d.rejected_paths.push(RejectedPath {
                chain: vec![request.principal.clone()],
                reason: sim_text!(
                    "services.security_simulator.redis.reason.redis_acl_user_marked_off_auth",
                    "Redis ACL user is marked 'off'; AUTH as this user fails."
                ),
            });
            d.limitations = limitations;
            return d;
        }

        let mut evidence = Vec::new();
        if cfg.is_some_and(|c| c.nopass_users.iter().any(|u| u == principal.id.as_str())) {
            evidence.push(Evidence {
                category: EvidenceCategory::Principals,
                summary: if principal.id.as_str() == "default" {
                    sim_text!(
                        "services.security_simulator.redis.evidence.user_default_nopass_unauthenticated_connections_run",
                        "User 'default' is nopass: unauthenticated connections run with these permissions."
                    )
                } else {
                    sim_text!(
                        "services.security_simulator.redis.evidence.user_nopass_password_authenticates",
                        "User '{principal}' is nopass: any password authenticates it.",
                        principal = principal.id
                    )
                },
                source: "ACL LIST".to_string(),
                is_runtime_observed: false,
            });
        }

        let table = CommandTable::for_snapshot(snapshot);
        let target = resolve_target(request.action.as_str(), table);
        if !target.known {
            limitations.push(sim_text!(
                "services.security_simulator.redis.limitation.command_not_command_table_all_rules",
                "Command '{target_name}' is not in the command table; only @all and rules naming it apply, and its key access is assumed to be read+write.",
                target_name = target.name
            ));
        }
        let need = target_need(&target, table);
        let (_, object) = request_object(request.resource.as_str());

        // What-if overlay grants are ACL SETUSER edits on the root selector (see render_change).
        let mut root = SelectorState::from_root(&principal.attributes);
        for g in snapshot.grants.iter().filter(|g| g.subject == principal.id) {
            let Ok(rule) = validate_command_rule_body(g.action.as_str()) else {
                continue;
            };
            match g.effect {
                Effect::Allow => {
                    root.apply(&format!("+{rule}"));
                    let (kind, obj) = request_object(g.resource.as_str());
                    match kind {
                        "key" => root.add_key(obj, true, true),
                        "channel" => root.add_channel(obj),
                        _ => {}
                    }
                }
                Effect::Deny | Effect::Revoke => {
                    root.apply(&format!("-{rule}"));
                }
            }
        }
        let selectors: Vec<SelectorState> = principal
            .attributes
            .redis_selectors
            .iter()
            .map(SelectorState::from_rule)
            .collect();

        let object_label = match need {
            TargetNeed::Channel { .. } => "channel",
            _ => "key",
        };

        let root_verdict = check_selector(&root, &target, need, object, table);
        let all = std::iter::once((0usize, &root, root_verdict)).chain(
            selectors
                .iter()
                .enumerate()
                .map(|(i, s)| (i + 1, s, check_selector(s, &target, need, object, table))),
        );
        let mut verdicts = Vec::new();
        for (idx, sel, v) in all {
            if v.command_ok && v.object_ok {
                let mut d = base_decision(request, Outcome::Allowed);
                let where_ = if idx == 0 {
                    "ACL root selector".to_string()
                } else {
                    format!("ACL selector #{idx}")
                };
                d.winning_paths.push(GrantPath {
                    chain: vec![request.principal.clone()],
                    grant_resource: request.resource.clone(),
                    grant_action: request.action.clone(),
                    effect: Effect::Allow,
                    delegable: false,
                    explanation: sim_text!(
                        "services.security_simulator.redis.explanation.allows_command_via_via",
                        "{where} allows command '{target_name}' via '{command_rule}' and {object_label} '{object}' via '{object_rule}'",
                        where = where_,
                        target_name = target.name,
                        command_rule = v.command_rule.unwrap_or_default(),
                        object_label = object_label,
                        object = object,
                        object_rule = v.object_rule.unwrap_or_default()
                    ),
                });
                d.evidence = evidence;
                d.limitations = limitations;
                return d;
            }
            verdicts.push((idx, sel, v));
        }

        let mut d = base_decision(request, Outcome::Denied);
        for (idx, sel, v) in verdicts {
            let where_ = if idx == 0 {
                "Root selector".to_string()
            } else {
                format!("Selector #{idx}")
            };
            if v.command_ok {
                let summary = pattern_summary(sel, need);
                d.rejected_paths.push(RejectedPath {
                    chain: vec![request.principal.clone()],
                    reason: sim_text!(
                        "services.security_simulator.redis.reason.command_permitted_via_but_does_not",
                        "{where}: command '{target_name}' is permitted via '{command_rule}', but {object_label} '{object}' does not match permitted {object_label} patterns{requirement} ({summary}).",
                        where = where_,
                        target_name = target.name,
                        command_rule = v.command_rule.unwrap_or_default(),
                        object_label = object_label,
                        object = object,
                        requirement = need_text(need),
                        summary = summary
                    ),
                });
                if idx == 0 {
                    evidence.push(Evidence {
                        category: EvidenceCategory::RowPolicies,
                        summary: sim_text!(
                            "services.security_simulator.redis.evidence.denied_redis_pattern_mismatch_outside",
                            "Denied by Redis {object_label} pattern mismatch: {object_label} '{object}' outside {summary}",
                            object_label = object_label,
                            object = object,
                            summary = summary
                        ),
                        source: "ACL LIST".to_string(),
                        is_runtime_observed: false,
                    });
                }
            } else {
                d.rejected_paths.push(RejectedPath {
                    chain: vec![request.principal.clone()],
                    reason: sim_text!(
                        "services.security_simulator.redis.reason.command_disallowed_acl_command_rules",
                        "{where}: command '{target_name}' is disallowed by ACL command rules ({rules}).",
                        where = where_,
                        target_name = target.name,
                        rules = v.command_rule.unwrap_or_else(|| "-@all".to_string())
                    ),
                });
                if idx == 0 {
                    evidence.push(Evidence {
                        category: EvidenceCategory::ObjectPermissions,
                        summary: sim_text!(
                            "services.security_simulator.redis.evidence.denied_redis_acl_command_rules",
                            "Denied by Redis ACL command rules for '{target_name}'.",
                            target_name = target.name
                        ),
                        source: "ACL LIST".to_string(),
                        is_runtime_observed: false,
                    });
                }
            }
        }
        d.evidence = evidence;
        d.limitations = limitations;
        d
    }

    fn plan_probe(
        &self,
        snapshot: &SecuritySnapshot,
        request: &AccessRequest,
        kind: ProbeKind,
    ) -> Result<ProbePlan, ProbeError> {
        validate_no_nul(request.principal.as_str())?;
        validate_no_nul(request.action.as_str())?;
        let (_, object) = request_object(request.resource.as_str());
        validate_no_nul(object)?;

        match kind {
            ProbeKind::NativePermissionCheck => {
                let table = CommandTable::for_snapshot(snapshot);
                let target = resolve_target(request.action.as_str(), table);
                let words = action_words(request.action.as_str());
                let info = table.get(&target.name);
                // argv as DRYRUN will see it: the command words, the key or channel at its
                // position, `x` placeholders up to the command's arity (DRYRUN checks arity), then
                // any extra words of the action as trailing options (`SET GET` → `SET k x GET`).
                // Without a key the extra words are the arguments themselves (`SELECT 0`).
                let head_len = if target.sub.is_some() { 2 } else { 1 }.min(words.len());
                let (head, extras) = words.split_at(head_len);
                let object_at = match target_need(&target, table) {
                    TargetNeed::None => None,
                    TargetNeed::Channel { .. } => Some(1usize),
                    TargetNeed::Key { .. } => Some(
                        info.map(|i| i.first_key)
                            .filter(|k| *k > 0)
                            .unwrap_or(head_len as i64) as usize,
                    ),
                };
                let min_args = info.map(|i| i.arity.unsigned_abs() as usize).unwrap_or(0);
                let mut argv: Vec<String> = head.to_vec();
                if let Some(at) = object_at {
                    argv.insert(at.min(argv.len()), object.to_string());
                    while argv.len() < min_args {
                        argv.push("x".to_string());
                    }
                    argv.extend_from_slice(extras);
                } else {
                    argv.extend_from_slice(extras);
                    while argv.len() < min_args {
                        argv.push("x".to_string());
                    }
                }
                let mut args = vec![
                    "ACL".to_string(),
                    "DRYRUN".to_string(),
                    quote_argument(request.principal.as_str().as_bytes()),
                ];
                args.extend(argv.iter().map(|w| quote_argument(w.as_bytes())));
                Ok(ProbePlan {
                    kind,
                    verification_level: VerificationLevel::NativePermissionFunction,
                    target_principal: request.principal.clone(),
                    target_resource: request.resource.clone(),
                    requires_ephemeral_connection: true,
                    requires_impersonation: false,
                    statements: vec![args.join(" ")],
                    cleanup_statements: Vec::new(),
                    row_limit: 1,
                    timeout_ms: 3_000,
                    notes: vec![
                        "ACL DRYRUN simulates command and key authorization in Redis 7+ without executing the command."
                            .to_string(),
                        "Arguments beyond the key are 'x' placeholders sized to the command's arity; give the full command as the action to check argument-dependent rules."
                            .to_string(),
                    ],
                })
            }
            _ => Err(ProbeError::Unsupported {
                reason: "Use ACL DRYRUN for Redis authorization verification.".to_string(),
            }),
        }
    }

    fn render_change(
        &self,
        change: &HypotheticalChange,
    ) -> Result<ChangeScript, UnsupportedChange> {
        match change {
            HypotheticalChange::GrantPrivilege {
                subject,
                resource,
                action,
                ..
            } => {
                validate_acl_text(AclText::UserName, subject.as_str())?;
                let rule = validate_command_rule_body(action.as_str())?;
                let user = quote_argument(subject.as_str().as_bytes());
                let (kind, object) = request_object(resource.as_str());
                let mut forward = vec![
                    "ACL".to_string(),
                    "SETUSER".to_string(),
                    user.clone(),
                    quote_argument(format!("+{rule}").as_bytes()),
                ];
                let mut warnings: Vec<SimText> = vec![sim_text!(
                    "services.security_simulator.redis.warning.run_acl_save_if_changes_must",
                    "Run ACL SAVE if changes must persist to the configured ACL file."
                )];
                let mut rollback = vec![format!("ACL SETUSER {user} -{rule}")];
                match kind {
                    "key" | "channel" => {
                        validate_acl_text(AclText::Pattern, object)?;
                        let sigil = if kind == "key" { '~' } else { '&' };
                        forward.push(quote_argument(format!("{sigil}{object}").as_bytes()));
                        if object.contains(['*', '?', '[', '\\']) {
                            warnings.push(sim_text!(
                                "services.security_simulator.redis.warning.contains_glob_characters_granted_pattern_not",
                                "'{object}' contains glob characters and is granted as a pattern, not a single {kind}.",
                                object = object,
                                kind = kind
                            ));
                        }
                        rollback.push(format!(
                            "Redis cannot remove a single {kind} pattern: re-apply the user's previous {kind} patterns after {}.",
                            if kind == "key" { "resetkeys" } else { "resetchannels" }
                        ));
                    }
                    _ => {}
                }
                Ok(ChangeScript {
                    dialect: "redis".to_string(),
                    forward_sql: vec![forward.join(" ")],
                    rollback_guidance: rollback,
                    prerequisites: vec![sim_text!(
                        "services.security_simulator.redis.script_prerequisite.requires_acl_setuser_administrative_privilege",
                        "Requires +acl|setuser administrative privilege."
                    )],
                    warnings,
                })
            }
            HypotheticalChange::RevokePrivilege {
                subject, action, ..
            }
            | HypotheticalChange::DenyPrivilege {
                subject, action, ..
            } => {
                validate_acl_text(AclText::UserName, subject.as_str())?;
                let rule = validate_command_rule_body(action.as_str())?;
                let user = quote_argument(subject.as_str().as_bytes());
                Ok(ChangeScript {
                    dialect: "redis".to_string(),
                    forward_sql: vec![format!(
                        "ACL SETUSER {user} {}",
                        quote_argument(format!("-{rule}").as_bytes())
                    )],
                    rollback_guidance: vec![format!("ACL SETUSER {user} +{rule}")],
                    prerequisites: Vec::new(),
                    warnings: vec![sim_text!(
                        "services.security_simulator.redis.warning.redis_no_per_key_deny_command",
                        "Redis has no per-key deny: -command removes the command for every key the user can reach."
                    )],
                })
            }
            _ => Err(UnsupportedChange {
                reason: sim_text!(
                    "services.security_simulator.redis.unsupported.edit_full_redis_acl_definitions_through",
                    "Edit full Redis ACL definitions through ACL SETUSER."
                ),
            }),
        }
    }
}

impl RedisSecurityAdapter {
    /// Builds the category map from `ACL CAT` + `ACL CAT <category>`, keeping key specs from the
    /// bundled table.
    async fn discover_acl_cat(
        &self,
        executor: &dyn QueryExecutor,
        profile: &ConnectionProfile,
        cancel: &CancelToken,
    ) -> Result<BTreeMap<String, RedisCommandInfo>, String> {
        let cats = run_discovery_query(executor, profile, "ACL CAT", cancel).await?;
        let col = value_column(&cats);
        let mut out: BTreeMap<String, RedisCommandInfo> = BTreeMap::new();
        for row in &cats.rows {
            let Some(cat) = cell_str(row, col) else {
                continue;
            };
            let cat = cat.to_ascii_lowercase();
            if !cat.bytes().all(|b| b.is_ascii_alphanumeric()) {
                continue;
            }
            let rs =
                run_discovery_query(executor, profile, &format!("ACL CAT {cat}"), cancel).await?;
            let c = value_column(&rs);
            for r in &rs.rows {
                if let Some(cmd) = cell_str(r, c) {
                    let cmd = cmd.to_ascii_lowercase();
                    let entry = out.entry(cmd.clone()).or_insert_with(|| {
                        let mut info = STATIC_COMMANDS.get(&cmd).cloned().unwrap_or_default();
                        info.categories.clear();
                        info
                    });
                    entry.categories.push(cat.clone());
                }
            }
        }
        // Containers (`config`) are not listed by ACL CAT; keep them so subcommands resolve.
        let containers: Vec<String> = out
            .keys()
            .filter_map(|k| k.split_once('|').map(|(c, _)| c.to_string()))
            .collect();
        for c in containers {
            out.entry(c.clone())
                .or_insert_with(|| STATIC_COMMANDS.get(&c).cloned().unwrap_or_default());
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests;
