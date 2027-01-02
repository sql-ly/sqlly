//! Runs a provider's own command line tool (`op`, `az`). Arguments go in as a
//! list, never through a shell, and never hold a secret.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use sqlly_core::{DisplayMessage, StudioError, StudioResult};

use super::http;

/// Long enough to answer a fingerprint or password prompt.
const TOOL_TIMEOUT: Duration = Duration::from_secs(120);

/// `PATH`, then the folders an app started from the desktop does not see.
fn search_dirs(path: Option<OsString>, home: Option<PathBuf>) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = path
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default();
    // A relative entry would run whatever sits in the current folder.
    dirs.retain(|dir| dir.is_absolute());
    if cfg!(not(windows)) {
        dirs.extend(["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"].map(PathBuf::from));
        dirs.extend(home.map(|home| home.join(".local").join("bin")));
    }
    dirs
}

pub(super) fn find(name: &str) -> Option<PathBuf> {
    let files: Vec<String> = if cfg!(windows) {
        vec![format!("{name}.exe"), format!("{name}.cmd")]
    } else {
        vec![name.to_string()]
    };
    search_dirs(std::env::var_os("PATH"), dirs::home_dir())
        .iter()
        .flat_map(|dir| files.iter().map(move |file| dir.join(file)))
        .find(|path| path.is_file())
}

/// What the tool printed. Its error text is passed on; its output never is.
pub(super) async fn run(
    provider: &'static str,
    name: &'static str,
    args: &[String],
) -> StudioResult<Vec<u8>> {
    let program = find(name).ok_or_else(|| {
        StudioError::AuthenticationMessage(
            DisplayMessage::new(
                "workbench.vault.errors.tool_missing",
                format!(
                    "{provider} needs its command line tool, {name}, which is not installed or not on the PATH."
                ),
            )
            .with_arg("provider", provider)
            .with_arg("tool", name),
        )
    })?;
    http::permit(provider, name)?;
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let output = tokio::time::timeout(TOOL_TIMEOUT, command.output())
        .await
        .map_err(|_| http::unreachable(provider, &format!("{name} did not answer in time")))?
        .map_err(|error| http::unreachable(provider, &format!("{name}: {error}")))?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    let message = String::from_utf8_lossy(&output.stderr);
    let message = if message.trim().is_empty() {
        format!("{name} failed ({})", output.status)
    } else {
        message.into_owned()
    };
    Err(http::refused(provider, &message))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_path_entries_are_never_searched() {
        let path = std::env::join_paths(["", ".", "bin"]).unwrap();
        assert!(
            search_dirs(Some(path), None)
                .iter()
                .all(|dir| dir.is_absolute())
        );
    }
}
