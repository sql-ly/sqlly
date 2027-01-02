//! `sqlly-cli team`: the shared query library of a SQLly team server, from
//! scripts and terminals.
//!
//! A command that changes the server says what it would do and stops; `--yes`
//! does it.

mod viewer;

use std::fmt::Write as _;
use std::io::{IsTerminal as _, Read as _};
use std::path::PathBuf;

use clap::Subcommand;
use serde_json::{Value, json};
use sqlly_services::team_client::{
    LinkDraft, LinkLimits, LinkParameter, People, TeamClient, TeamConnection, TeamDraft, TeamError,
    TeamLibrary, TeamQuery,
};

use crate::agent::{CliError, ExitCode, emit};

/// For pipelines: both are used instead of the saved server.
const URL_VARIABLE: &str = "SQLLY_TEAM_URL";
const KEY_VARIABLE: &str = "SQLLY_TEAM_KEY";

#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, Subcommand)]
enum Action {
    /// Connect to a team server with a library key from its Library page.
    /// The key is read from stdin or SQLLY_TEAM_KEY.
    Connect {
        /// Address people open the server at, such as https://sql.example.com.
        url: String,
    },
    /// Forget the server and its key on this computer.
    Disconnect,
    /// List the queries you can read.
    List {
        /// Words to find in the name, description, folder, author or text.
        words: Vec<String>,
        /// Only this folder and the ones in it.
        #[arg(long, default_value = "")]
        folder: String,
    },
    /// Print a query's text.
    Show {
        /// Id, or a name only one query has.
        query: String,
        /// An earlier version, by its number from `history`.
        #[arg(long, value_name = "NUMBER")]
        version: Option<u64>,
    },
    /// Share a file as a new query, or save it over one with --query.
    Save {
        file: PathBuf,
        /// Query to save over, by id or name.
        #[arg(long)]
        query: Option<String>,
        /// The version the file started from, from `show --json`. Without it,
        /// the newest version is replaced.
        #[arg(long, value_name = "NUMBER", requires = "query")]
        from: Option<u64>,
        /// Name of the query. Default for a new one: the file's name.
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        folder: Option<String>,
        #[arg(long)]
        description: Option<String>,
        /// Connection it is written for, by name.
        #[arg(long)]
        connection: Option<String>,
        #[arg(long)]
        database: Option<String>,
        /// Profile of a new query, by id or name. Only needed with several.
        #[arg(long, conflicts_with = "query")]
        profile: Option<String>,
        /// Save it.
        #[arg(long)]
        yes: bool,
    },
    /// List the earlier versions of a query.
    History { query: String },
    /// Bring back an earlier version as the newest one.
    Restore {
        query: String,
        #[arg(value_name = "VERSION")]
        version: u64,
        /// Restore it.
        #[arg(long)]
        yes: bool,
    },
    /// List the links to a query.
    Links { query: String },
    /// Make a link that runs a query for people without a SQL client.
    Link {
        query: String,
        /// Title the visitors see. Default: the query's name.
        #[arg(long)]
        title: Option<String>,
        #[arg(long, default_value = "")]
        description: String,
        /// Person who may open it. Can be repeated.
        #[arg(long = "user", value_name = "USER")]
        users: Vec<String>,
        /// Group whose members may open it. Can be repeated.
        #[arg(long = "group", value_name = "GROUP")]
        groups: Vec<String>,
        /// Let everyone who can sign in to the server open it.
        #[arg(long, conflicts_with_all = ["users", "groups"])]
        everyone: bool,
        /// Type of a parameter: text, integer, number, date, datetime or
        /// boolean. Text without it. Can be repeated.
        #[arg(long = "param", value_name = "NAME=TYPE")]
        parameters: Vec<String>,
        /// Parameter that may be left empty. Can be repeated.
        #[arg(long = "optional", value_name = "NAME")]
        optional: Vec<String>,
        /// Column to hide, such as *email*. Can be repeated.
        #[arg(long = "hide", value_name = "COLUMN")]
        hide: Vec<String>,
        #[arg(long, default_value_t = 1000)]
        rows: u32,
        #[arg(long, default_value_t = 30)]
        seconds: u32,
        /// Runs at the same time.
        #[arg(long, default_value_t = 2)]
        at_once: u32,
        /// Days until it ends. Without it, the link works until it is revoked.
        #[arg(long)]
        days: Option<u32>,
        /// Make it.
        #[arg(long)]
        yes: bool,
    },
    /// End a link for good.
    Revoke {
        /// The link's address or id.
        link: String,
        /// Revoke it.
        #[arg(long)]
        yes: bool,
    },
    /// Run one job for a team server's viewer page.
    #[command(hide = true)]
    ViewerRun,
}

type Done = Result<(String, Value), CliError>;

pub async fn run(args: Args, json: bool) -> ExitCode {
    if matches!(args.action, Action::ViewerRun) {
        return match viewer::run().await {
            Ok(()) => ExitCode::Ok,
            Err(error) => {
                eprintln!("viewer run: {error}");
                ExitCode::Error
            }
        };
    }
    match act(args.action).await {
        Ok((text, value)) => emit(json, Some(text), Ok(value)),
        Err(error) => emit(json, None, Err(error)),
    }
}

fn failed(error: TeamError) -> CliError {
    let message = match &error {
        TeamError::NotConnected => {
            "no team server is connected; run: sqlly-cli team connect https://…".to_string()
        }
        TeamError::Changed(current) => format!(
            "{} changed this query first; it is now version {}. Read it with `team show`, then save \
             again with --from {}",
            current.updated_by, current.revision, current.revision
        ),
        TeamError::Refused(code) => match code.as_str() {
            "signed_out" => {
                "the library key is not valid any more; make a new one on the server's \
                             Library page and connect again"
                    .into()
            }
            "not_found" => "there is no such query or link, or it is not yours to see".into(),
            "not_yours" => "you may read this query and not do this with it".into(),
            "link_refused" => "a link only runs statements that read, and this one could change \
                               something"
                .into(),
            "link_unnamed" => {
                "a link needs named parameters: write :name instead of ? or $1".into()
            }
            "link_unsupported" => {
                "queries with parameters cannot be shared as a link on this kind of database".into()
            }
            "link_no_connection" => {
                "the query names no connection of its profile; set one with --connection".into()
            }
            "link_not_allowed" => {
                "a link shows results to others, and you may not export from this \
                                   profile, or this server opens no links; ask your administrator"
                    .into()
            }
            "link_needs_names" => {
                "this server only opens links for people or groups they name; name some".into()
            }
            "wrong_origin" => {
                "this is not the team server's own address; connect again with the address people \
                 open in the browser"
                    .into()
            }
            code => format!("the team server refused: {code}"),
        },
        error => error.to_string(),
    };
    match error {
        TeamError::Address | TeamError::NotConnected => CliError::usage(message),
        TeamError::Refused(_) | TeamError::Changed(_) => CliError::policy(message, None),
        TeamError::Unreachable(_) | TeamError::NotTeamServer(_) => CliError::connection(message),
        TeamError::Store(_) => CliError::io(message),
    }
}

fn variable(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn client() -> Result<TeamClient, CliError> {
    match (variable(URL_VARIABLE), variable(KEY_VARIABLE)) {
        (Some(url), Some(key)) => TeamClient::new(&url, &key),
        _ => TeamConnection::default().open(),
    }
    .map_err(failed)
}

/// A query by id, or by a name that only one has.
fn pick<'a>(library: &'a TeamLibrary, wanted: &str) -> Result<&'a TeamQuery, CliError> {
    if let Some(query) = library.queries.iter().find(|q| q.id == wanted) {
        return Ok(query);
    }
    let named: Vec<&TeamQuery> = library
        .queries
        .iter()
        .filter(|q| q.name.eq_ignore_ascii_case(wanted))
        .collect();
    match named.as_slice() {
        [query] => Ok(query),
        [] => Err(CliError::not_found(format!("no query is called {wanted}"))),
        many => {
            let ids: Vec<&str> = many.iter().map(|q| q.id.as_str()).collect();
            Err(CliError::usage(format!(
                "{} queries are called {wanted}; use an id: {}",
                many.len(),
                ids.join(", ")
            )))
        }
    }
}

async fn find(client: &TeamClient, wanted: &str) -> Result<TeamQuery, CliError> {
    let library = client.library("", "").await.map_err(failed)?;
    pick(&library, wanted).cloned()
}

fn planned(plan: String) -> (String, Value) {
    let value = json!({ "plan": plan, "done": false });
    (
        format!("{plan}\nNothing was done. Add --yes to do it."),
        value,
    )
}

fn place(query: &TeamQuery) -> String {
    if query.folder.is_empty() {
        query.name.clone()
    } else {
        format!("{}/{}", query.folder, query.name)
    }
}

fn summary(query: &TeamQuery) -> Value {
    json!({
        "id": query.id, "name": query.name, "folder": query.folder,
        "description": query.description, "profile": query.profile, "author": query.author,
        "updatedBy": query.updated_by, "updatedAt": query.updated_at, "version": query.revision,
    })
}

/// Text for a terminal: names come from colleagues, and an escape sequence
/// in one must not reach it.
fn plain(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

async fn act(action: Action) -> Done {
    match action {
        Action::Connect { url } => {
            let key = match variable(KEY_VARIABLE) {
                Some(key) => key,
                None => {
                    if std::io::stdin().is_terminal() {
                        eprintln!("Paste the library key, press Enter, then Ctrl+D:");
                    }
                    let mut key = String::new();
                    std::io::stdin()
                        .take(4096)
                        .read_to_string(&mut key)
                        .map_err(|e| CliError::io(e.to_string()))?;
                    key
                }
            };
            if key.trim().is_empty() {
                return Err(CliError::usage("no library key was given"));
            }
            let client = TeamClient::new(&url, &key).map_err(failed)?;
            let library = client.library("", "").await.map_err(failed)?;
            TeamConnection::default().save(&client).map_err(failed)?;
            Ok((
                format!(
                    "Connected to {} as {}. You can read {} queries.",
                    client.address(),
                    plain(&library.user),
                    library.queries.len()
                ),
                json!({ "url": client.address(), "user": library.user,
                        "queries": library.queries.len() }),
            ))
        }
        Action::Disconnect => {
            TeamConnection::default().forget().map_err(failed)?;
            Ok((
                "Forgotten on this computer. The key still works until it ends or you revoke it \
                 on the server's Library page."
                    .into(),
                json!({ "connected": false }),
            ))
        }
        Action::List { words, folder } => {
            let library = client()?
                .library(&words.join(" "), &folder)
                .await
                .map_err(failed)?;
            let mut text = String::new();
            for query in &library.queries {
                let _ = writeln!(
                    text,
                    "{}  {}  ({}, version {})",
                    query.id,
                    plain(&place(query)),
                    plain(&query.author),
                    query.revision
                );
            }
            if library.queries.is_empty() {
                text.push_str("No query matches.");
            }
            let queries: Vec<Value> = library.queries.iter().map(summary).collect();
            Ok((text.trim_end().into(), json!({ "queries": queries })))
        }
        Action::Show { query, version } => {
            let client = client()?;
            let query = find(&client, &query).await?;
            let mut value = summary(&query);
            let sql = match version.filter(|v| *v != query.revision) {
                Some(version) => {
                    value["version"] = version.into();
                    client.version(&query.id, version).await.map_err(failed)?
                }
                None => query.sql.clone(),
            };
            value["sql"] = sql.as_str().into();
            value["connection"] = json!(query.connection);
            value["database"] = json!(query.database);
            Ok((sql, value))
        }
        Action::Save {
            file,
            query,
            from,
            name,
            folder,
            description,
            connection,
            database,
            profile,
            yes,
        } => {
            let sql = std::fs::read_to_string(&file)
                .map_err(|e| CliError::io(format!("{}: {e}", file.display())))?;
            let client = client()?;
            let library = client.library("", "").await.map_err(failed)?;
            if let Some(wanted) = query {
                let query = pick(&library, &wanted)?;
                let old = TeamDraft::of(query);
                let draft = TeamDraft {
                    sql,
                    name: name.unwrap_or(old.name),
                    folder: folder.or(old.folder),
                    description: description.or(old.description),
                    connection: connection.or(old.connection),
                    database: database.or(old.database),
                    revision: from.unwrap_or(old.revision),
                };
                if !yes {
                    return Ok(planned(format!(
                        "Would save {} over version {} of {}.",
                        file.display(),
                        draft.revision,
                        plain(&place(query))
                    )));
                }
                let saved = client.update(&query.id, &draft).await.map_err(failed)?;
                return Ok(saved_as(&saved));
            }
            let name = match name {
                Some(name) => name,
                None => file
                    .file_stem()
                    .map(|stem| stem.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            };
            let profile = match (&profile, library.profiles.as_slice()) {
                (None, [only]) => only,
                (None, _) => {
                    let names: Vec<&str> = library.profiles.iter().map(|p| p.id.as_str()).collect();
                    return Err(CliError::usage(format!(
                        "say who can find it with --profile: {}",
                        names.join(", ")
                    )));
                }
                (Some(wanted), profiles) => profiles
                    .iter()
                    .find(|p| p.id == *wanted || p.name.eq_ignore_ascii_case(wanted))
                    .ok_or_else(|| CliError::not_found(format!("no profile is called {wanted}")))?,
            };
            if !yes {
                return Ok(planned(format!(
                    "Would share {} as {} with everyone who can open {}.",
                    file.display(),
                    plain(&name),
                    plain(&profile.name)
                )));
            }
            let draft = TeamDraft {
                name,
                sql,
                connection,
                database,
                description,
                folder,
                revision: 0,
            };
            let saved = client.share(&profile.id, &draft).await.map_err(failed)?;
            Ok(saved_as(&saved))
        }
        Action::History { query } => {
            let query = find(&client()?, &query).await?;
            let mut text = format!(
                "{}  {}  {} (current)",
                query.revision,
                query.updated_at.format("%Y-%m-%d %H:%M:%SZ"),
                plain(&query.updated_by)
            );
            let mut versions = Vec::new();
            for version in &query.versions {
                let _ = write!(
                    text,
                    "\n{}  {}  {}",
                    version.revision,
                    version.at.format("%Y-%m-%d %H:%M:%SZ"),
                    plain(&version.by)
                );
                versions.push(json!({
                    "version": version.revision, "name": version.name, "by": version.by,
                    "at": version.at,
                }));
            }
            Ok((
                text,
                json!({ "id": query.id, "version": query.revision, "earlier": versions }),
            ))
        }
        Action::Restore {
            query,
            version,
            yes,
        } => {
            let client = client()?;
            let query = find(&client, &query).await?;
            if !query.versions.iter().any(|v| v.revision == version) {
                return Err(CliError::not_found(format!(
                    "{} has no earlier version {version}",
                    plain(&query.name)
                )));
            }
            if !yes {
                return Ok(planned(format!(
                    "Would bring back version {version} of {} in place of version {}.",
                    plain(&place(&query)),
                    query.revision
                )));
            }
            let saved = client
                .restore(&query.id, version, query.revision)
                .await
                .map_err(failed)?;
            Ok(saved_as(&saved))
        }
        Action::Links { query } => {
            let client = client()?;
            let query = find(&client, &query).await?;
            let links = client.links(&query.id).await.map_err(failed)?;
            let mut text = String::new();
            let mut values = Vec::new();
            for link in &links {
                let state = if link.live { "open" } else { "ended" };
                let _ = writeln!(text, "{state}  {}  {}", link.url, plain(&link.title));
                values.push(json!({
                    "url": link.url, "title": link.title, "live": link.live,
                    "version": link.revision, "expiresAt": link.expires_at,
                }));
            }
            if links.is_empty() {
                text.push_str("No links that you can manage.");
            }
            Ok((text.trim_end().into(), json!({ "links": values })))
        }
        Action::Link {
            query,
            title,
            description,
            users,
            groups,
            everyone,
            parameters,
            optional,
            hide,
            rows,
            seconds,
            at_once,
            days,
            yes,
        } => {
            if !everyone && users.is_empty() && groups.is_empty() {
                return Err(CliError::usage(
                    "say who may open it: --user, --group or --everyone",
                ));
            }
            let client = client()?;
            let query = find(&client, &query).await?;
            let names = client.parameters(&query.id).await.map_err(failed)?;
            let parameters = declared(&names, &parameters, &optional).map_err(CliError::usage)?;
            let draft = LinkDraft {
                title: title.unwrap_or_else(|| query.name.clone()),
                description,
                people: (!everyone).then_some(People { users, groups }),
                limits: LinkLimits {
                    rows,
                    seconds,
                    at_once,
                },
                days,
                parameters,
                hide,
            };
            if !yes {
                return Ok(planned(link_plan(&query, &draft)));
            }
            let link = client.make_link(&query.id, &draft).await.map_err(failed)?;
            Ok((
                link.url.clone(),
                json!({ "url": link.url, "expiresAt": link.expires_at }),
            ))
        }
        Action::Revoke { link, yes } => {
            let id = link.rsplit('/').next().unwrap_or_default();
            if id.is_empty() {
                return Err(CliError::usage("give the link's address or id"));
            }
            if !yes {
                return Ok(planned("Would end this link for good.".into()));
            }
            let link = client()?.revoke_link(id).await.map_err(failed)?;
            Ok((
                format!("Ended: {}", plain(&link.title)),
                json!({ "title": link.title, "live": link.live }),
            ))
        }
        Action::ViewerRun => Err(CliError::internal("handled before")),
    }
}

fn saved_as(query: &TeamQuery) -> (String, Value) {
    (
        format!(
            "Saved {} as version {}.",
            plain(&place(query)),
            query.revision
        ),
        summary(query),
    )
}

fn link_plan(query: &TeamQuery, draft: &LinkDraft) -> String {
    let who = match &draft.people {
        None => "everyone who can sign in to the server".to_string(),
        Some(people) => {
            let names: Vec<&str> = people
                .users
                .iter()
                .chain(&people.groups)
                .map(String::as_str)
                .collect();
            names.join(", ")
        }
    };
    let mut plan = format!(
        "Would let {} run version {} of {}, read-only and with your access: at most {} rows, {} \
         seconds and {} runs at once",
        plain(&who),
        query.revision,
        plain(&place(query)),
        draft.limits.rows,
        draft.limits.seconds,
        draft.limits.at_once
    );
    match draft.days {
        Some(days) => _ = write!(plan, ", for {days} days."),
        None => plan.push_str(", until it is revoked."),
    }
    for parameter in &draft.parameters {
        let need = if parameter.required {
            "required"
        } else {
            "optional"
        };
        let _ = write!(plan, "\n  {}: {}, {need}", parameter.name, parameter.kind);
    }
    plan
}

/// The statement's parameters with the types given on the command line.
fn declared(
    names: &[String],
    types: &[String],
    optional: &[String],
) -> Result<Vec<LinkParameter>, String> {
    const KINDS: [&str; 6] = ["text", "integer", "number", "date", "datetime", "boolean"];
    let known = |wanted: &str| names.iter().any(|n| n.eq_ignore_ascii_case(wanted));
    let mut given = Vec::new();
    for pair in types {
        let (name, kind) = pair
            .split_once('=')
            .ok_or_else(|| format!("write --param {pair}=TYPE"))?;
        if !KINDS.contains(&kind) {
            return Err(format!("{kind} is not a type; use {}", KINDS.join(", ")));
        }
        given.push((name, kind));
    }
    let named = given.iter().map(|(name, _)| *name);
    for name in named.chain(optional.iter().map(String::as_str)) {
        if !known(name) {
            return Err(format!("the query has no parameter {name}"));
        }
    }
    Ok(names
        .iter()
        .map(|name| LinkParameter {
            name: name.clone(),
            label: name.clone(),
            kind: given
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(name))
                .map_or("text", |(_, kind)| kind)
                .to_string(),
            required: !optional.iter().any(|n| n.eq_ignore_ascii_case(name)),
            default: String::new(),
            choices: Vec::new(),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn library(names: &[(&str, &str)]) -> TeamLibrary {
        let queries: Vec<Value> = names
            .iter()
            .map(|(id, name)| {
                json!({
                    "id": id, "profile": "p", "name": name, "sql": "select 1", "author": "ana",
                    "updatedBy": "ana", "updatedAt": "2026-12-24T00:00:00Z", "revision": 1,
                })
            })
            .collect();
        serde_json::from_value(json!({ "queries": queries, "profiles": [], "user": "ana" }))
            .unwrap()
    }

    #[test]
    fn a_name_two_queries_have_is_not_guessed() {
        let library = library(&[("1", "Orders"), ("2", "orders"), ("3", "Late")]);
        assert_eq!(pick(&library, "late").unwrap().id, "3");
        assert_eq!(pick(&library, "2").unwrap().id, "2");
        let error = pick(&library, "orders").unwrap_err();
        assert!(error.body.message.contains("1, 2"));
        assert!(pick(&library, "none").is_err());
    }

    #[test]
    fn parameters_are_text_and_required_until_said_otherwise() {
        let names = ["since".to_string(), "top".into()];
        let own = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let all = declared(&names, &own(&["Since=date"]), &own(&["top"])).unwrap();
        assert_eq!((all[0].kind.as_str(), all[0].required), ("date", true));
        assert_eq!((all[1].kind.as_str(), all[1].required), ("text", false));
        for (types, optional) in [
            (own(&["until=date"]), own(&[])),
            (own(&["since=sql"]), own(&[])),
            (own(&["since"]), own(&[])),
            (own(&[]), own(&["until"])),
        ] {
            assert!(declared(&names, &types, &optional).is_err());
        }
    }

    #[test]
    fn a_colleagues_name_cannot_drive_the_terminal() {
        assert_eq!(plain("a\u{1b}[2Jb\u{7}"), "a[2Jb");
    }
}
