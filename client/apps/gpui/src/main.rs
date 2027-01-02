// GUI subsystem on Windows: without this every launch also opens a console
// window. Logs still reach the diagnostic log file; stdout/stderr are simply
// not attached to a console in release use.
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

#[cfg(not(target_arch = "wasm32"))]
fn main() -> std::process::ExitCode {
    // reqwest is built with `rustls-no-provider`; install the workspace's one
    // compiled provider (ring) as the process default before any HTTPS client
    // (store, Azure, AI providers) is constructed.
    let _ = rustls::crypto::ring::default_provider().install_default();

    // AWS and Google sign-in for the document stores.
    sqlly_services::cloud_auth::docstore::install();

    // AI clients launch `SQLLY mcp`: serve MCP on stdio and never open a window.
    #[cfg(not(feature = "app-store"))]
    if std::env::args_os().nth(1).is_some_and(|arg| arg == "mcp") {
        return sqlly_cli::run_app_mcp(std::env::args_os().skip(2));
    }

    sqlly_gpui::run_native();
    std::process::ExitCode::SUCCESS
}

/// The browser build drives the library through the `apps/browser` wasm
/// entry point; this binary target does nothing on wasm.
#[cfg(target_arch = "wasm32")]
fn main() {}
