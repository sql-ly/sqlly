//! `sqlly-cli api`: SQLly's saved connections over HTTP for editors and
//! scripts on this computer. Reads only, on loopback only, behind a token.

mod error;
mod gate;
mod language;
mod routes;
mod state;
#[cfg(test)]
mod tests;

use std::io::BufRead;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use sqlly_cli::mcp::http::generate_bearer_token;
use sqlly_services::Services;
use sqlly_services::mcp::audit::{audit_dir, prune_older_than};
use sqlly_services::mcp::broker::with_app_fallback;
use sqlly_services::mcp::host::{FilePolicy, FileStore, McpHost, PolicySource};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::agent::{CliError, ExitCode, emit, emit_raw};
use state::Api;

const DEFAULT_PORT: u16 = 47850;
const OPENAPI: &str = include_str!("openapi.json");
const KEYRING_SERVICE: &str = "SQLLY.local-api";
const KEYRING_ACCOUNT: &str = "token";
/// How long running requests get to end once the server is told to stop.
const STOP_GRACE: Duration = Duration::from_secs(5);
/// How often results nobody asked for again are looked at.
const SWEEP_EVERY: Duration = Duration::from_secs(60);

#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(flatten)]
    serve: ServeArgs,
    #[command(subcommand)]
    action: Option<Action>,
}

#[derive(Debug, clap::Args)]
struct ServeArgs {
    /// Port on 127.0.0.1. 0 picks a free one.
    #[arg(long, default_value_t = DEFAULT_PORT)]
    port: u16,
    /// Use the token kept in the system's credential store (see `api token`)
    /// instead of a new one for this run.
    #[arg(long, conflicts_with = "token_stdin")]
    stored_token: bool,
    /// Read the token from the first line of standard input, and stop when
    /// standard input closes. For programs that start the API themselves.
    #[arg(long)]
    token_stdin: bool,
    /// Also apply the `.sqlly-mcp.json` rules of this folder.
    #[arg(long)]
    workspace: Option<PathBuf>,
}

#[derive(Debug, clap::Subcommand)]
enum Action {
    /// Print the token kept in the system's credential store, making one the first time.
    Token {
        /// Replace the token. Programs that hold the old one lose access at the next start.
        #[arg(long, conflicts_with = "delete")]
        rotate: bool,
        /// Remove the token.
        #[arg(long)]
        delete: bool,
    },
    /// Print the OpenAPI description of the API.
    Openapi,
}

pub async fn run(args: Args, json: bool) -> ExitCode {
    match args.action {
        None => match serve(args.serve, json).await {
            Ok(()) => ExitCode::Ok,
            Err(error) => emit(json, None, Err(error)),
        },
        Some(Action::Token { delete: true, .. }) => {
            let text = "The stored token was removed.".to_string();
            emit(
                json,
                Some(text),
                delete_token().map(|()| json!({ "deleted": true })),
            )
        }
        Some(Action::Token { rotate, .. }) => match stored_token(rotate) {
            Ok(token) => emit(
                json,
                Some(token.clone()),
                Ok(json!({ "token": token, "rotated": rotate })),
            ),
            Err(error) => emit(json, None, Err(error)),
        },
        Some(Action::Openapi) => emit_raw(json, OPENAPI.trim_end().to_string(), Ok(())),
    }
}

fn credential_error(error: keyring::Error) -> CliError {
    CliError::io(format!("the system's credential store refused: {error}"))
}

fn token_entry() -> Result<keyring::Entry, CliError> {
    keyring::Entry::new(KEYRING_SERVICE, KEYRING_ACCOUNT).map_err(credential_error)
}

fn stored_token(rotate: bool) -> Result<String, CliError> {
    let entry = token_entry()?;
    if !rotate {
        match entry.get_password() {
            Ok(token) if check_token(&token).is_ok() => return Ok(token),
            Ok(_) | Err(keyring::Error::NoEntry) => {}
            Err(error) => return Err(credential_error(error)),
        }
    }
    let token = generate_bearer_token();
    entry.set_password(&token).map_err(credential_error)?;
    Ok(token)
}

fn delete_token() -> Result<(), CliError> {
    match token_entry()?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(error) => Err(credential_error(error)),
    }
}

/// A token short enough to guess would leave the API open to any program on
/// the computer.
fn check_token(token: &str) -> Result<(), CliError> {
    if token.len() < 32 || !token.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(CliError::usage(
            "the token must have at least 32 characters, without spaces",
        ));
    }
    Ok(())
}

/// The token from standard input. `stop` is cancelled once input closes, so a
/// server started by an editor never outlives it.
async fn token_from_stdin(stop: CancellationToken) -> Result<String, CliError> {
    let (send, receive) = tokio::sync::oneshot::channel();
    // A plain thread: a blocked read in the runtime would hold up its end.
    std::thread::spawn(move || {
        let mut input = std::io::stdin().lock();
        let mut line = String::new();
        let read = input.read_line(&mut line).map(|_| line);
        let _ = send.send(read);
        let _ = std::io::copy(&mut input, &mut std::io::sink());
        stop.cancel();
    });
    let line = receive
        .await
        .map_err(|_| CliError::io("standard input could not be read"))?
        .map_err(|error| CliError::io(error.to_string()))?;
    let token = line.trim().to_string();
    check_token(&token)?;
    Ok(token)
}

async fn serve(args: ServeArgs, json: bool) -> Result<(), CliError> {
    let stop = CancellationToken::new();
    let token = if args.token_stdin {
        token_from_stdin(stop.clone()).await?
    } else if args.stored_token {
        stored_token(false)?
    } else {
        generate_bearer_token()
    };

    // Files and other servers stay closed here as for AI, in DuckDB itself too.
    sqlly_engines::duckdb::serve_only_ai();
    let host = Arc::new(McpHost::new(
        with_app_fallback(Services::new()),
        Arc::new(FileStore),
        Arc::new(FilePolicy),
    ));
    if let Some(folder) = args.workspace {
        host.set_workspace_roots(&[folder]);
    }
    if let Some(age) = FilePolicy.load().audit_retention.max_age() {
        let _ = prune_older_than(&audit_dir(), age);
    }

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, args.port))
        .await
        .map_err(|error| {
            CliError::io(format!(
                "could not listen on 127.0.0.1:{}: {error}",
                args.port
            ))
        })?;
    let port = listener
        .local_addr()
        .map_err(|error| CliError::io(error.to_string()))?
        .port();
    let url = format!("http://127.0.0.1:{port}");
    if !args.stored_token && !args.token_stdin {
        eprintln!("Token for this run: {token}");
    }
    emit(
        json,
        Some(format!("SQLly API on {url}/v1 (Ctrl+C stops it)")),
        Ok(json!({ "url": url, "port": port, "version": env!("CARGO_PKG_VERSION") })),
    );

    let on_interrupt = stop.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            on_interrupt.cancel();
        }
    });
    serve_on(listener, Api::new(host, token, port), stop).await
}

async fn sweep(api: &Api) {
    loop {
        tokio::time::sleep(SWEEP_EVERY).await;
        api.sweep();
    }
}

async fn serve_on(
    listener: TcpListener,
    api: Arc<Api>,
    stop: CancellationToken,
) -> Result<(), CliError> {
    let app = routes::router(api.clone());
    let stopped = stop.clone();
    let server = async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move { stopped.cancelled().await })
            .await
    };
    let overdue = async {
        stop.cancelled().await;
        api.cancel_all();
        tokio::time::sleep(STOP_GRACE).await;
    };
    tokio::select! {
        result = server => result.map_err(|error| CliError::io(error.to_string())),
        _ = overdue => Ok(()),
        () = sweep(&api) => Ok(()),
    }
}
