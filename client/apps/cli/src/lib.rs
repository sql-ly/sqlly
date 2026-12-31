//! The parts of the command line the desktop app also runs: `SQLLY mcp` serves
//! the same MCP server as `sqlly-cli mcp`, so AI clients can launch the app
//! itself and no separate program has to be installed.

pub mod fabric_cmd;
pub mod fabric_columns;
pub mod mcp;

/// Options of `mcp` when it serves (rather than runs a subcommand).
#[derive(Debug, clap::Args)]
pub struct ServeArgs {
    /// Exit after this many seconds without a request (overrides the policy file only downward).
    #[arg(long)]
    pub idle_timeout_secs: Option<u64>,
    /// Optional workspace directory used to load `.sqlly-mcp.json` before MCP roots arrive.
    #[arg(long)]
    pub workspace: Option<std::path::PathBuf>,
    /// Serve MCP over Streamable HTTP/SSE on this address (e.g. `127.0.0.1:8787`) instead of stdio.
    #[arg(long)]
    pub http: Option<String>,
    /// Bearer token required on HTTP `/mcp` requests (random 32-byte hex token generated if omitted).
    #[arg(long)]
    pub token: Option<String>,
    /// Allow binding `--http` to a non-loopback address. Refused when Settings ▸ AI ▸ MCP
    /// only allows HTTP connections from this computer.
    #[arg(long)]
    pub allow_remote: bool,
}

/// Serves MCP over HTTP when an address is given, otherwise over stdio.
///
/// Refuses while "Clear all data" is not finished: every request is written to
/// the log in the folder that the app is about to delete.
pub async fn serve_mcp(args: ServeArgs) -> anyhow::Result<()> {
    sqlly_services::pending_reset::may_save().map_err(anyhow::Error::msg)?;
    mcp::install_tunnel_resolver();
    sqlly_engines::duckdb::serve_only_ai();
    match args.http {
        Some(addr) => {
            mcp::run_http(
                &addr,
                args.token,
                args.allow_remote,
                args.idle_timeout_secs,
                args.workspace,
            )
            .await
        }
        None => mcp::run(args.idle_timeout_secs, args.workspace).await,
    }
}

#[derive(clap::Parser)]
#[command(name = "SQLLY mcp", about = "Serve MCP to AI clients")]
struct AppMcpCli {
    #[command(flatten)]
    serve: ServeArgs,
}

/// Runs `SQLLY mcp <args>` until the client disconnects. Blocks the caller.
/// Stdout carries the protocol, so logs and errors go to stderr only.
pub fn run_app_mcp(args: impl Iterator<Item = std::ffi::OsString>) -> std::process::ExitCode {
    use clap::Parser as _;
    let cli = match AppMcpCli::try_parse_from(std::iter::once("SQLLY mcp".into()).chain(args)) {
        Ok(cli) => cli,
        Err(error) => {
            let _ = error.print();
            return std::process::ExitCode::from(error.exit_code() as u8);
        }
    };
    sqlly_core::install_panic_hook();
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .try_init();
    sqlly_core::raise_open_file_limit();
    let result = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(anyhow::Error::from)
        .and_then(|runtime| runtime.block_on(serve_mcp(cli.serve)));
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("SQLLY MCP server failed: {error:#}");
            std::process::ExitCode::FAILURE
        }
    }
}
