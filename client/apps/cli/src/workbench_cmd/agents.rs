//! `sqlly-cli agents`: keys, scopes and activity of the Agent Hub.

use std::fmt::Write as _;

use chrono::{DateTime, Duration, Utc};
use serde_json::{Value, json};
use sqlly_services::agent_hub::activity::{self, LOOK_BACK};
use sqlly_services::agent_hub::clients::Client;
use sqlly_services::agent_hub::key::parse_columns;
use sqlly_services::agent_hub::store::withdraw_changes;
use sqlly_services::agent_hub::{
    AgentKey, AgentScope, ColumnRule, HubStore, KEY_ENV, KeyStatus, endpoint,
};
use sqlly_services::mcp::audit::{AuditOutcome, AuditRecord, read_recent};
use sqlly_services::mcp::policy::ConnectionScope;
use sqlly_services::mcp::store_view::StoreView;

use crate::agent::{CliError, ExitCode, emit};

const DEFAULT_DAYS: u32 = 90;

#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, clap::Subcommand)]
enum Action {
    /// List the keys, what they used and when they end.
    List,
    /// Show one key and its scope.
    Show { key: String },
    /// Create a key. It is printed once.
    Create {
        name: String,
        #[command(flatten)]
        scope: ScopeArgs,
        /// Days until the key ends; 0 for never.
        #[arg(long, default_value_t = DEFAULT_DAYS)]
        days: u32,
        #[arg(long)]
        yes: bool,
    },
    /// Change a key. Only what is given changes; an empty value clears a list.
    Edit {
        key: String,
        #[arg(long)]
        name: Option<String>,
        #[command(flatten)]
        scope: ScopeArgs,
        /// Days from now until the key ends; 0 for never.
        #[arg(long)]
        days: Option<u32>,
        #[arg(long)]
        yes: bool,
    },
    /// Replace the secret of a key and keep its scope. Open sessions end.
    Renew {
        key: String,
        #[arg(long)]
        yes: bool,
    },
    /// End a key for good, with its open sessions and waiting changes.
    Revoke {
        key: String,
        #[arg(long)]
        yes: bool,
    },
    /// Forget a key that has ended. Its activity stays in the log.
    Delete {
        key: String,
        #[arg(long)]
        yes: bool,
    },
    /// What a key did, newest first.
    Activity {
        key: String,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Turn away agents without a key, or let them in again.
    RequireKey {
        #[arg(value_parser = ["on", "off"])]
        state: String,
        #[arg(long)]
        yes: bool,
    },
    /// What to paste into a client.
    Setup {
        #[arg(value_parser = Client::ALL.map(Client::id))]
        client: String,
        #[arg(long, default_value_t = endpoint::DEFAULT_PORT)]
        port: u16,
    },
    /// Serve all keys to the agents on this computer until interrupted.
    Serve {
        #[arg(long, default_value_t = endpoint::DEFAULT_PORT)]
        port: u16,
        #[arg(long)]
        workspace: Option<std::path::PathBuf>,
    },
}

#[derive(Debug, Default, clap::Args)]
struct ScopeArgs {
    /// Connection the key may use, by name or id. Repeat for more.
    #[arg(long = "connection")]
    connections: Vec<String>,
    /// Every connection, also those added later.
    #[arg(long, conflicts_with = "connections")]
    all_connections: bool,
    /// Database the key may use, with * and ?. Repeat for more.
    #[arg(long = "database")]
    databases: Vec<String>,
    /// Table the key may read, as schema.table; schema.* for a schema.
    #[arg(long = "table")]
    tables: Vec<String>,
    /// Table the key may never read.
    #[arg(long = "deny-table")]
    deny_tables: Vec<String>,
    /// The only columns to show of a table: schema.table:id,name
    #[arg(long = "columns")]
    columns: Vec<String>,
    /// Columns never to show: schema.table:email,phone
    #[arg(long = "hide-columns")]
    hide_columns: Vec<String>,
    /// View that may be read without looking through it.
    #[arg(long = "trust-view")]
    trusted_views: Vec<String>,
    /// Tool the key may use; without this, the standard set.
    #[arg(long = "tool")]
    tools: Vec<String>,
    /// Whether the agent may propose changes for you to approve.
    #[arg(long, value_name = "true|false")]
    propose_changes: Option<bool>,
    #[arg(long, value_name = "true|false")]
    mask_personal_data: Option<bool>,
    /// Whether it may read your saved queries, snippets and history.
    #[arg(long, value_name = "true|false")]
    saved_resources: Option<bool>,
    /// Most rows in one answer.
    #[arg(long)]
    max_rows: Option<usize>,
    #[arg(long)]
    queries_per_minute: Option<u32>,
    #[arg(long)]
    changes_per_minute: Option<u32>,
    /// Most rows read in one UTC day; 0 for no limit.
    #[arg(long)]
    rows_per_day: Option<u64>,
}

/// `None` when the flag was not given, an empty list when it was given empty.
fn list(values: &[String]) -> Option<Vec<String>> {
    (!values.is_empty()).then(|| {
        values
            .iter()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .collect()
    })
}

fn column_rule(text: &str) -> Result<(String, Vec<String>), CliError> {
    let mut rules = parse_columns(text).map_err(CliError::usage)?;
    match (rules.pop(), rules.is_empty()) {
        (Some(rule), true) => Ok(rule),
        _ => Err(CliError::usage(
            "name one table per --columns or --hide-columns",
        )),
    }
}

impl ScopeArgs {
    /// A limit given as an empty text, as from an unset shell variable. In a
    /// new key it would mean no limit at all.
    fn blank_limit(&self) -> Option<&'static str> {
        [
            ("--connection", &self.connections),
            ("--database", &self.databases),
            ("--table", &self.tables),
            ("--deny-table", &self.deny_tables),
            ("--columns", &self.columns),
            ("--hide-columns", &self.hide_columns),
            ("--trust-view", &self.trusted_views),
            ("--tool", &self.tools),
        ]
        .into_iter()
        .find(|(_, values)| values.iter().any(|value| value.trim().is_empty()))
        .map(|(flag, _)| flag)
    }

    fn apply(&self, scope: &mut AgentScope, store: &StoreView) -> Result<(), CliError> {
        if self.all_connections {
            scope.connections = ConnectionScope::All;
        } else if let Some(names) = list(&self.connections) {
            let mut ids = Vec::new();
            for name in names {
                let profile = uuid::Uuid::parse_str(&name)
                    .ok()
                    .and_then(|id| store.profile(id))
                    .or_else(|| store.profile_by_name(&name))
                    .ok_or_else(|| CliError::not_found(format!("no connection named {name}")))?;
                ids.push(profile.id.0);
            }
            scope.connections = ConnectionScope::Allow(ids);
        }
        if let Some(databases) = list(&self.databases) {
            scope.databases = databases;
        }
        if let Some(tables) = list(&self.tables) {
            scope.tables.allow = tables;
        }
        if let Some(tables) = list(&self.deny_tables) {
            scope.tables.deny = tables;
        }
        if !self.columns.is_empty() || !self.hide_columns.is_empty() {
            // Each flag replaces its own half of the rules, never the other.
            let mut rules = std::mem::take(&mut scope.columns);
            for rule in &mut rules {
                if !self.columns.is_empty() {
                    rule.allow.clear();
                }
                if !self.hide_columns.is_empty() {
                    rule.deny.clear();
                }
            }
            rules.retain(|rule| !rule.allow.is_empty() || !rule.deny.is_empty());
            for text in list(&self.columns).unwrap_or_default() {
                let (table, allow) = column_rule(&text)?;
                rules.push(ColumnRule {
                    table,
                    allow,
                    deny: Vec::new(),
                });
            }
            for text in list(&self.hide_columns).unwrap_or_default() {
                let (table, deny) = column_rule(&text)?;
                rules.push(ColumnRule {
                    table,
                    allow: Vec::new(),
                    deny,
                });
            }
            scope.columns = rules;
        }
        if let Some(views) = list(&self.trusted_views) {
            scope.trusted_views = views;
        }
        if let Some(tools) = list(&self.tools) {
            scope.tools = tools;
        }
        if let Some(value) = self.propose_changes {
            scope.propose_changes = value;
        }
        if let Some(value) = self.mask_personal_data {
            scope.mask_personal_data = value;
        }
        if let Some(value) = self.saved_resources {
            scope.saved_resources = value;
        }
        if let Some(value) = self.max_rows {
            scope.max_rows = value;
        }
        if let Some(value) = self.queries_per_minute {
            scope.queries_per_minute = value;
        }
        if let Some(value) = self.changes_per_minute {
            scope.changes_per_minute = value;
        }
        if let Some(value) = self.rows_per_day {
            scope.rows_per_day = (value > 0).then_some(value);
        }
        Ok(())
    }
}

fn ends(days: u32, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    (days > 0).then(|| now + Duration::days(i64::from(days)))
}

/// A key by id, name or last four characters. An ended key is only meant when
/// no active one fits.
fn find<'a>(
    keys: &'a [AgentKey],
    wanted: &str,
    now: DateTime<Utc>,
) -> Result<&'a AgentKey, CliError> {
    let mut found: Vec<&AgentKey> = keys
        .iter()
        .filter(|key| {
            key.id.to_string() == wanted
                || key.name.eq_ignore_ascii_case(wanted)
                || key.hint == wanted
        })
        .collect();
    if found.len() > 1 {
        let active: Vec<&AgentKey> = found
            .iter()
            .copied()
            .filter(|key| key.status(now) == KeyStatus::Active)
            .collect();
        if active.len() == 1 {
            found = active;
        }
    }
    match found.as_slice() {
        [one] => Ok(one),
        [] => Err(CliError::not_found(format!("no agent key called {wanted}"))),
        _ => Err(CliError::usage(format!(
            "several keys are called {wanted}; use the id from `sqlly-cli agents list`"
        ))),
    }
}

fn day(at: Option<DateTime<Utc>>) -> String {
    at.map_or_else(|| "never".into(), |at| at.format("%Y-%m-%d").to_string())
}

fn joined(values: &[String], none: &str) -> String {
    if values.is_empty() {
        none.to_string()
    } else {
        values.join(", ")
    }
}

fn describe(
    name: &str,
    scope: &AgentScope,
    end: Option<DateTime<Utc>>,
    store: &StoreView,
) -> String {
    let connections = match &scope.connections {
        ConnectionScope::All => "every connection".to_string(),
        ConnectionScope::Allow(ids) => {
            let names: Vec<String> = ids
                .iter()
                .map(|id| {
                    store
                        .profile(*id)
                        .map_or_else(|| format!("{id} (deleted)"), |p| p.name.clone())
                })
                .collect();
            joined(&names, "none, so the key cannot read anything yet")
        }
    };
    let mut out = String::new();
    let _ = writeln!(out, "Key:              {name}");
    let _ = writeln!(out, "Ends:             {}", day(end));
    let _ = writeln!(out, "Connections:      {connections}");
    let _ = writeln!(out, "Databases:        {}", joined(&scope.databases, "all"));
    let _ = writeln!(
        out,
        "Tables:           {}",
        joined(&scope.tables.allow, "all")
    );
    let _ = writeln!(
        out,
        "Never tables:     {}",
        joined(&scope.tables.deny, "none")
    );
    for rule in &scope.columns {
        if !rule.allow.is_empty() {
            let _ = writeln!(
                out,
                "Only columns:     {}: {}",
                rule.table,
                rule.allow.join(", ")
            );
        }
        if !rule.deny.is_empty() {
            let _ = writeln!(
                out,
                "Hidden columns:   {}: {}",
                rule.table,
                rule.deny.join(", ")
            );
        }
    }
    let _ = writeln!(
        out,
        "Trusted views:    {}",
        joined(&scope.trusted_views, "none")
    );
    let _ = writeln!(
        out,
        "Tools:            {}",
        joined(&scope.tools, "standard set")
    );
    let yes = |value: bool| if value { "yes" } else { "no" };
    let _ = writeln!(out, "Propose changes:  {}", yes(scope.propose_changes));
    let _ = writeln!(out, "Mask personal:    {}", yes(scope.mask_personal_data));
    let _ = writeln!(out, "Saved queries:    {}", yes(scope.saved_resources));
    let _ = writeln!(
        out,
        "Limits:           {} rows an answer, {} queries and {} changes a minute, {} rows a day",
        scope.max_rows,
        scope.queries_per_minute,
        scope.changes_per_minute,
        scope
            .rows_per_day
            .map_or_else(|| "unlimited".into(), |rows| rows.to_string()),
    );
    out.trim_end().to_string()
}

/// A key without its digest, which is of no use to a reader.
fn as_json(key: &AgentKey, now: DateTime<Utc>) -> Value {
    json!({
        "id": key.id,
        "name": key.name,
        "hint": key.hint,
        "status": key.status(now),
        "created_at": key.created_at,
        "expires_at": key.expires_at,
        "revoked_at": key.revoked_at,
        "scope": key.scope,
    })
}

fn outcome(record: &AuditRecord) -> (&'static str, &str) {
    match &record.outcome {
        AuditOutcome::Ok => ("ok", ""),
        AuditOutcome::Refused(why) => ("refused", why),
        AuditOutcome::Error(why) => ("failed", why),
    }
}

type Output = (String, Value);

/// Show what would change, and stop there without `--yes`.
fn confirmed(yes: bool, plan: String) -> Result<String, CliError> {
    if yes {
        Ok(plan)
    } else {
        Err(CliError::usage(format!(
            "{plan}\nNothing was changed. Run it again with --yes."
        )))
    }
}

fn secret_output(key: &AgentKey, secret: &str, now: DateTime<Utc>) -> Output {
    let text = format!(
        "{secret}\n\nThis is the only time the key for {} is shown. Put it in {KEY_ENV} where the agent runs, then see `sqlly-cli agents setup`.",
        key.name
    );
    let mut data = as_json(key, now);
    data["key"] = json!(secret);
    (text, data)
}

fn act(action: Action) -> Result<Output, CliError> {
    let store = HubStore::default();
    let hub = store.load().map_err(CliError::io)?;
    let now = Utc::now();
    let connections = || StoreView::load().map_err(CliError::io);
    match action {
        Action::List => {
            let records = read_recent(LOOK_BACK).map_err(CliError::io)?;
            let mut text = String::new();
            let mut data = Vec::new();
            for key in &hub.keys {
                let used = activity::summarize(&records, key.id);
                let _ = writeln!(
                    text,
                    "{}  {}  {}  ends {}  {} calls, {} refused  last used {}",
                    key.id,
                    key.label(),
                    key.status(now).as_str(),
                    day(key.expires_at),
                    used.calls,
                    used.refused,
                    day(used.last_used),
                );
                let mut entry = as_json(key, now);
                entry["recent"] = json!({
                    "calls": used.calls,
                    "refused": used.refused,
                    "failed": used.failed,
                    "rows": used.rows,
                    "last_used": used.last_used,
                });
                data.push(entry);
            }
            if hub.keys.is_empty() {
                text.push_str("No agent keys yet. Create one with `sqlly-cli agents create`.\n");
            }
            let running = endpoint::running(store.dir(), now).map(|status| status.url);
            let _ = write!(
                text,
                "Agents without a key: {}. Endpoint: {}.",
                if hub.require_key {
                    "turned away"
                } else {
                    "allowed"
                },
                running.as_deref().unwrap_or("not running"),
            );
            Ok((
                text,
                json!({ "keys": data, "require_key": hub.require_key, "endpoint": running }),
            ))
        }
        Action::Show { key } => {
            let key = find(&hub.keys, &key, now)?;
            let text = describe(&key.label(), &key.scope, key.expires_at, &connections()?);
            Ok((
                format!("{text}\nStatus:           {}", key.status(now).as_str()),
                as_json(key, now),
            ))
        }
        Action::Create {
            name,
            scope: args,
            days,
            yes,
        } => {
            if let Some(flag) = args.blank_limit() {
                return Err(CliError::usage(format!(
                    "{flag} is empty; leave it out for no limit of this kind"
                )));
            }
            let connections = connections()?;
            let mut scope = AgentScope::default();
            args.apply(&mut scope, &connections)?;
            if let Some(problem) = scope.problem() {
                return Err(CliError::usage(problem));
            }
            let end = ends(days, now);
            confirmed(yes, describe(&name, &scope, end, &connections))?;
            let (key, secret) = store.create(&name, scope, end, now).map_err(CliError::io)?;
            Ok(secret_output(&key, &secret, now))
        }
        Action::Edit {
            key,
            name,
            scope: args,
            days,
            yes,
        } => {
            let connections = connections()?;
            let key = find(&hub.keys, &key, now)?;
            let mut scope = key.scope.clone();
            args.apply(&mut scope, &connections)?;
            if let Some(problem) = scope.problem() {
                return Err(CliError::usage(problem));
            }
            let end = days.map_or(key.expires_at, |days| ends(days, now));
            let name = name.unwrap_or_else(|| key.name.clone());
            let plan = confirmed(yes, describe(&name, &scope, end, &connections))?;
            let key = store
                .edit(key.id, &name, scope, end)
                .map_err(CliError::io)?;
            Ok((plan, as_json(&key, now)))
        }
        Action::Renew { key, yes } => {
            let key = find(&hub.keys, &key, now)?;
            confirmed(
                yes,
                format!(
                    "{} gets a new secret and its open sessions end.",
                    key.label()
                ),
            )?;
            let (key, secret) = store.renew(key.id).map_err(CliError::io)?;
            Ok(secret_output(&key, &secret, now))
        }
        Action::Revoke { key, yes } => {
            let key = find(&hub.keys, &key, now)?;
            confirmed(
                yes,
                format!("{} ends for good, with its open sessions.", key.label()),
            )?;
            let key = store.revoke(key.id, now).map_err(CliError::io)?;
            let dropped = withdraw_changes(key.id);
            let mut data = as_json(&key, now);
            data["changes_withdrawn"] = json!(dropped);
            Ok((
                format!("{} is revoked. Changes withdrawn: {dropped}.", key.label()),
                data,
            ))
        }
        Action::Delete { key, yes } => {
            let key = find(&hub.keys, &key, now)?;
            confirmed(yes, format!("{} is removed from the list.", key.label()))?;
            store.delete(key.id, now).map_err(CliError::io)?;
            Ok((
                format!("{} is deleted.", key.label()),
                json!({ "id": key.id }),
            ))
        }
        Action::Activity { key, limit } => {
            let key = find(&hub.keys, &key, now)?;
            let mut records = read_recent(LOOK_BACK).map_err(CliError::io)?;
            records.sort_by_key(|record| std::cmp::Reverse(record.ts));
            let own: Vec<&AuditRecord> = activity::of_key(&records, key.id)
                .into_iter()
                .take(limit)
                .collect();
            let mut text = String::new();
            for record in &own {
                let (state, why) = outcome(record);
                let _ = writeln!(
                    text,
                    "{}  {}  {}  {}  {}",
                    record.ts.format("%Y-%m-%d %H:%M:%S"),
                    record.tool,
                    record.connection_name.as_deref().unwrap_or("-"),
                    state,
                    if why.is_empty() {
                        record.sql_redacted.as_deref().unwrap_or_default()
                    } else {
                        why
                    },
                );
            }
            if own.is_empty() {
                text.push_str("Nothing recorded for this key.");
            }
            Ok((text.trim_end().to_string(), json!({ "records": own })))
        }
        Action::RequireKey { state, yes } => {
            let require = state == "on";
            let plan = if require {
                "Agents without a key are turned away, open sessions included."
            } else {
                "Agents without a key are let in again, under the connection rules alone."
            };
            confirmed(yes, plan.to_string())?;
            store.set_require_key(require).map_err(CliError::io)?;
            Ok((plan.to_string(), json!({ "require_key": require })))
        }
        Action::Setup { client, port } => {
            let client = Client::ALL
                .into_iter()
                .find(|known| known.id() == client)
                .ok_or_else(|| CliError::usage("unknown client"))?;
            let setup = client.setup(&endpoint::url(port));
            let intro = match client.file() {
                Some(file) => {
                    format!("Add this to {file} and set {KEY_ENV} where the client runs:")
                }
                None => format!("Set {KEY_ENV} where the client runs, then use:"),
            };
            Ok((
                format!("{intro}\n\n{}", setup.trim_end()),
                json!({ "client": client.id(), "file": client.file(), "setup": setup }),
            ))
        }
        // Handled before, because it does not return.
        Action::Serve { .. } => Err(CliError::internal("serve runs by itself")),
    }
}

pub async fn run(args: Args, json: bool) -> ExitCode {
    if let Action::Serve { port, workspace } = args.action {
        let stop = tokio_util::sync::CancellationToken::new();
        let interrupted = stop.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                interrupted.cancel();
            }
        });
        return match sqlly_cli::mcp::run_agents(port, workspace, stop).await {
            Ok(()) => ExitCode::Ok,
            Err(error) => emit(json, None, Err(CliError::io(error.to_string()))),
        };
    }
    match act(args.action) {
        Ok((text, data)) => emit(json, Some(text), Ok(data)),
        Err(error) => emit(json, None, Err(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_value_clears_a_list_and_a_missing_flag_keeps_it() {
        assert_eq!(list(&[]), None);
        assert_eq!(list(&[String::new()]), Some(Vec::new()));
        assert_eq!(list(&[" a ".into()]), Some(vec!["a".to_string()]));
    }

    #[test]
    fn a_blank_limit_is_noticed_before_a_key_is_made() {
        let blank = ScopeArgs {
            tables: vec![" ".into()],
            ..ScopeArgs::default()
        };
        assert_eq!(blank.blank_limit(), Some("--table"));
        assert_eq!(ScopeArgs::default().blank_limit(), None);
    }

    #[test]
    fn hiding_a_column_keeps_the_other_column_rules() {
        let rule = |allow: &[&str], deny: &[&str]| ColumnRule {
            table: "sales.customers".into(),
            allow: allow.iter().map(|c| (*c).to_string()).collect(),
            deny: deny.iter().map(|c| (*c).to_string()).collect(),
        };
        let mut scope = AgentScope {
            columns: vec![rule(&["id", "name"], &["email"])],
            ..AgentScope::default()
        };
        let args = ScopeArgs {
            hide_columns: vec!["sales.customers:phone".into()],
            ..ScopeArgs::default()
        };
        args.apply(&mut scope, &StoreView::default()).unwrap();
        assert_eq!(
            scope.columns,
            [rule(&["id", "name"], &[]), rule(&[], &["phone"])]
        );
    }

    #[test]
    fn a_column_rule_needs_a_table_and_columns() {
        let (table, columns) = column_rule("sales.customers: email, phone").unwrap();
        assert_eq!(table, "sales.customers");
        assert_eq!(columns, ["email", "phone"]);
        for wrong in ["sales.customers", "sales.customers:", ":email", ":"] {
            assert!(column_rule(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn a_change_waits_for_yes() {
        assert!(confirmed(false, "plan".into()).is_err());
        assert_eq!(confirmed(true, "plan".into()).unwrap(), "plan");
    }
}
