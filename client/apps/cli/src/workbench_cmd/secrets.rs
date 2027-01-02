//! `sqlly-cli secrets`: which connections read their password from a secret
//! manager, whether a reference works, and the sign-in it needs. No command
//! prints a secret or takes one as an argument.

use std::fmt::Write as _;
use std::io::{IsTerminal, Read};
use std::time::Duration;

use serde_json::{Value, json};
use sqlly_core::ConnectionProfile;
use sqlly_core::external_secret::ExternalSecret;
use sqlly_services::vault::{self, LoginState};

use crate::agent::connections::{load_store, resolve_connection, store_path};
use crate::agent::{CliError, ExitCode, emit};

/// How long to wait for temporary logins to be given back.
const REVOKE_LIMIT: Duration = Duration::from_secs(5);

#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, clap::Subcommand)]
enum Command {
    /// List connections that use a secret manager.
    List,
    /// Read a secret and report whether it worked, without showing it.
    Test(Target),
    /// Let an imported connection read its secret and send it to its server.
    Allow {
        /// Connection name or id.
        connection: String,
        /// Make the change; without it the plan is printed.
        #[arg(long)]
        yes: bool,
    },
    /// Save the AppRole secret id or Conjur API key, read from standard input.
    Login {
        #[command(flatten)]
        target: Target,
        /// Make the change; without it the plan is printed.
        #[arg(long)]
        yes: bool,
    },
    /// Remove a saved AppRole secret id or Conjur API key.
    Logout {
        #[command(flatten)]
        target: Target,
        /// Make the change; without it the plan is printed.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, clap::Args)]
#[group(required = true, multiple = false)]
struct Target {
    /// Connection name or id.
    connection: Option<String>,
    /// A reference: op://vault/item/field, or its JSON form.
    #[arg(long)]
    reference: Option<String>,
}

pub async fn run(args: Args, json: bool) -> ExitCode {
    let result = match args.command {
        Command::List => list().await,
        Command::Test(target) => test(&target).await,
        Command::Allow { connection, yes } => allow(&connection, yes),
        Command::Login { target, yes } => login(&target, yes).await,
        Command::Logout { target, yes } => logout(&target, yes).await,
    };
    match result {
        Ok((text, data)) => emit(json, Some(text), Ok(data)),
        Err(error) => emit(json, None, Err(error)),
    }
}

type Outcome = Result<(String, Value), CliError>;

fn reference_of(profile: &ConnectionProfile) -> Result<ExternalSecret, CliError> {
    match ExternalSecret::of_profile(profile) {
        Some(Ok(secret)) => Ok(secret),
        Some(Err(problem)) => Err(CliError::usage(problem.fallback())),
        None => Err(CliError::usage(format!(
            "connection '{}' does not use a secret manager",
            profile.name
        ))),
    }
}

impl Target {
    fn secret(&self) -> Result<ExternalSecret, CliError> {
        if let Some(reference) = &self.reference {
            return ExternalSecret::parse(reference)
                .map_err(|problem| CliError::usage(problem.fallback()));
        }
        let name = self.connection.as_deref().unwrap_or_default();
        let profile = resolve_connection(&load_store(&store_path())?, name)?;
        if vault::needs_approval(&profile) {
            return Err(not_allowed(&profile));
        }
        reference_of(&profile)
    }
}

/// Even a test signs in to the address an imported file chose.
fn not_allowed(profile: &ConnectionProfile) -> CliError {
    CliError::policy(
        format!(
            "connection '{}' was imported and may not read its secret yet",
            profile.name
        ),
        Some(format!(
            "check it, then run: sqlly-cli secrets allow \"{}\"",
            profile.name
        )),
    )
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> sqlly_core::StudioResult<T> + Send + 'static,
) -> Result<T, CliError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| CliError::internal(error.to_string()))?
        .map_err(CliError::from)
}

fn login_words(state: &LoginState) -> String {
    match state {
        LoginState::NotNeeded => "the provider's own sign-in".to_string(),
        LoginState::Environment(name) => format!("from {name}"),
        LoginState::Saved => "saved on this computer".to_string(),
        LoginState::Missing => "missing".to_string(),
    }
}

async fn list() -> Outcome {
    let store = load_store(&store_path())?;
    let mut text = String::new();
    let mut rows = Vec::new();
    for profile in &store.profiles {
        let Some(secret) = ExternalSecret::of_profile(profile) else {
            continue;
        };
        let secret = match secret {
            Ok(secret) => secret,
            Err(problem) => {
                let _ = writeln!(text, "{}: {}", profile.name, problem.fallback());
                rows.push(json!({
                    "connection": profile.name,
                    "id": profile.id.0,
                    "problem": problem.fallback(),
                }));
                continue;
            }
        };
        let asked = secret.clone();
        let sign_in = match blocking(move || vault::login_state(&asked)).await {
            Ok(state) => login_words(&state),
            Err(error) => format!("unknown ({})", error.body.message),
        };
        let allowed = !vault::needs_approval(profile);
        let _ = writeln!(
            text,
            "{}: {} {}, {}; sign-in: {sign_in}{}",
            profile.name,
            secret.provider_name(),
            secret.place(),
            secret.item(),
            if allowed { "" } else { "; not allowed yet" }
        );
        rows.push(json!({
            "connection": profile.name,
            "id": profile.id.0,
            "provider": secret.provider_name(),
            "place": secret.place(),
            "item": secret.item(),
            "supplies_username": secret.supplies_username(),
            "sign_in": sign_in,
            "allowed": allowed,
        }));
    }
    if rows.is_empty() {
        text.push_str("No connection uses a secret manager.");
    }
    Ok((text.trim_end().to_string(), json!({ "connections": rows })))
}

async fn test(target: &Target) -> Outcome {
    let secret = target.secret()?;
    let tested = vault::test(&secret).await;
    // A test of a database role made a login; do not leave it behind.
    vault::shutdown(REVOKE_LIMIT);
    let report = tested?;
    let mut text = format!(
        "{} returned a password for {}.",
        secret.provider_name(),
        secret.item()
    );
    if let Some(username) = &report.username {
        let _ = write!(text, " User name: {username}.");
    }
    if let Some(left) = report.lease {
        let _ = write!(
            text,
            " It was a temporary login for {} seconds.",
            left.as_secs()
        );
    }
    Ok((
        text,
        json!({
            "provider": secret.provider_name(),
            "item": secret.item(),
            "username": report.username,
            "lease_seconds": report.lease.map(|left| left.as_secs()),
        }),
    ))
}

/// The plan, or what was done.
fn done(plan: String, yes: bool) -> (String, Value) {
    let text = if yes {
        plan.clone()
    } else {
        format!("Plan: {plan}\nNothing was changed. Run again with --yes.")
    };
    (text, json!({ "plan": plan, "changed": yes }))
}

fn allow(connection: &str, yes: bool) -> Outcome {
    let profile = resolve_connection(&load_store(&store_path())?, connection)?;
    let secret = reference_of(&profile)?;
    let mut plan = format!(
        "let connection '{}' read {} from {} {} and send it to {}:{}",
        profile.name,
        secret.item(),
        secret.provider_name(),
        secret.place(),
        profile.server,
        profile.port
    );
    let hosts = vault::goes_through(&profile);
    if !hosts.is_empty() {
        let _ = write!(plan, " by way of {}", hosts.join(", "));
    }
    if yes {
        vault::approve(&profile)?;
    }
    Ok(done(plan, yes))
}

/// The reference, when its provider needs a saved sign-in.
fn needs_login(target: &Target) -> Result<ExternalSecret, CliError> {
    let secret = target.secret()?;
    if secret.login_secret_id().is_none() {
        return Err(CliError::usage(format!(
            "{} signs in by itself here, so there is no secret to keep",
            secret.provider_name()
        )));
    }
    Ok(secret)
}

async fn login(target: &Target, yes: bool) -> Outcome {
    let secret = needs_login(target)?;
    let plan = format!(
        "save the sign-in secret for {} {} in the system credential store",
        secret.provider_name(),
        secret.place()
    );
    if yes {
        let mut input = std::io::stdin();
        if input.is_terminal() {
            return Err(CliError::usage(
                "pipe the secret id or API key into this command, so it is not shown or kept in the shell history",
            ));
        }
        let mut value = String::new();
        input
            .read_to_string(&mut value)
            .map_err(|error| CliError::io(error.to_string()))?;
        if value.trim().is_empty() {
            return Err(CliError::usage("standard input was empty"));
        }
        blocking(move || vault::save_login(&secret, &value)).await?;
    }
    Ok(done(plan, yes))
}

async fn logout(target: &Target, yes: bool) -> Outcome {
    let secret = needs_login(target)?;
    let plan = format!(
        "remove the saved sign-in secret for {} {}",
        secret.provider_name(),
        secret.place()
    );
    if yes {
        blocking(move || vault::remove_login(&secret)).await?;
    }
    Ok(done(plan, yes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Debug, Parser)]
    struct Cli {
        #[command(flatten)]
        args: Args,
    }

    #[test]
    fn a_target_is_a_connection_or_a_reference() {
        assert!(Cli::try_parse_from(["s", "test"]).is_err());
        assert!(Cli::try_parse_from(["s", "test", "Orders"]).is_ok());
        assert!(Cli::try_parse_from(["s", "test", "--reference", "op://a/b/c"]).is_ok());
        assert!(Cli::try_parse_from(["s", "test", "Orders", "--reference", "op://a/b/c"]).is_err());
    }

    #[test]
    fn a_plan_says_nothing_was_changed() {
        let (text, data) = done("do it".to_string(), false);
        assert!(text.contains("--yes"));
        assert_eq!(data["changed"], false);
    }

    #[test]
    fn a_provider_with_its_own_sign_in_keeps_no_secret() {
        let target = Target {
            connection: None,
            reference: Some("op://a/b/c".to_string()),
        };
        assert!(needs_login(&target).is_err());
    }
}
