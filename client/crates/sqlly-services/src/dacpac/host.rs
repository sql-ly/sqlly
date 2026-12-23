//! Finds and runs the DacFx helper process.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::time::Instant;

use super::error::DacpacError;

pub type CancelFlag = Arc<AtomicBool>;

const CANCEL_POLL: Duration = Duration::from_millis(100);
const STDERR_LINES: usize = 40;

/// Runs one request. The seam tests replace: the real one is [`HostProcess`].
#[async_trait]
pub trait DacHost: Send + Sync {
    /// Sends `request` (one JSON line) and hands every output line to
    /// `on_line`. Once `cancel` is set the helper is told to stop and gets
    /// `grace` to do it before it is killed.
    async fn run(
        &self,
        request: &str,
        cancel: &CancelFlag,
        grace: Duration,
        on_line: &mut (dyn FnMut(String) + Send),
    ) -> Result<HostExit, DacpacError>;
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct HostExit {
    /// The last lines of stderr, for the log and for a crash message.
    pub stderr: String,
    /// It did not stop in time and was killed.
    pub killed: bool,
}

pub struct HostProcess {
    program: PathBuf,
    args: Vec<std::ffi::OsString>,
    env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
}

impl HostProcess {
    pub fn new(program: PathBuf) -> Self {
        Self {
            program,
            args: Vec::new(),
            env: Vec::new(),
        }
    }

    pub fn from_launch(launch: super::components::Launch) -> Self {
        Self {
            program: launch.program,
            args: launch.args,
            env: launch.env,
        }
    }

    /// The helper that ships with this copy of SQLLY, started with the .NET
    /// runtime and the Microsoft packages Settings ▸ DACPAC points at.
    pub fn bundled() -> Result<Self, DacpacError> {
        Self::configured(&super::components::DacpacSettings::load())
    }

    pub fn configured(settings: &super::components::DacpacSettings) -> Result<Self, DacpacError> {
        super::components::launch(settings).map(Self::from_launch)
    }
}

#[async_trait]
impl DacHost for HostProcess {
    async fn run(
        &self,
        request: &str,
        cancel: &CancelFlag,
        grace: Duration,
        on_line: &mut (dyn FnMut(String) + Send),
    ) -> Result<HostExit, DacpacError> {
        let mut command = Command::new(&self.program);
        command
            .args(&self.args)
            .envs(self.env.iter().map(|(k, v)| (k, v)));
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // No debugger or profiler port into a process holding a password.
            .env("DOTNET_EnableDiagnostics", "0")
            .kill_on_drop(true);
        #[cfg(windows)]
        // CREATE_NO_WINDOW: no console flash.
        command.creation_flags(0x0800_0000);

        let mut child = command
            .spawn()
            .map_err(|error| DacpacError::component_failed(error.to_string()))?;
        let (Some(mut stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(DacpacError::component_failed("no pipes"));
        };

        let stderr_tail = tokio::spawn(async move {
            let mut tail = VecDeque::with_capacity(STDERR_LINES);
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if tail.len() == STDERR_LINES {
                    tail.pop_front();
                }
                tail.push_back(line);
            }
            Vec::from(tail).join("\n")
        });

        // The helper may already have exited; its own output says why.
        let _ = stdin.write_all(request.as_bytes()).await;
        let _ = stdin.write_all(b"\n").await;
        let _ = stdin.flush().await;

        let mut lines = BufReader::new(stdout).lines();
        let mut poll = tokio::time::interval(CANCEL_POLL);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut deadline: Option<Instant> = None;
        let mut killed = false;
        loop {
            tokio::select! {
                line = lines.next_line() => match line {
                    Ok(Some(line)) => on_line(line),
                    Ok(None) => break,
                    Err(error) => return Err(DacpacError::component_failed(error.to_string())),
                },
                _ = poll.tick() => match deadline {
                    None if cancel.load(Ordering::Relaxed) => {
                        let _ = stdin.write_all(b"{\"cancel\":true}\n").await;
                        let _ = stdin.flush().await;
                        deadline = Some(Instant::now() + grace);
                    }
                    Some(at) if Instant::now() >= at => {
                        killed = true;
                        let _ = child.start_kill();
                        break;
                    }
                    _ => {}
                },
            }
        }
        // Open until here: the helper cancels itself when its input closes.
        drop(stdin);
        let _ = child.wait().await;
        Ok(HostExit {
            stderr: stderr_tail.await.unwrap_or_default(),
            killed,
        })
    }
}

/// Points at another helper build; for development and tests. Read by
/// [`super::components::locate_helper`] before Settings and the shipped copy.
pub(super) const OVERRIDE_VARIABLE: &str = "SQLLY_DACFX_HOST";

/// The helper shipped with this copy of SQLLY, if any.
pub fn locate_host() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    find_host(&exe, cfg!(debug_assertions))
}

fn find_host(exe: &Path, development: bool) -> Option<PathBuf> {
    let find = |exe: &Path| {
        candidates(exe, development)
            .into_iter()
            .find(|path| path.is_file())
    };
    // Started through a link (winget's `sqlly` alias is one), the helper is
    // beside the program the link leads to.
    find(exe).or_else(|| find(&exe.canonicalize().ok()?))
}

/// Pure: where the helper can be, best first. `development` adds the folder
/// `scripts/build-dacfx-host.sh` writes to, above `target/<profile>`.
fn candidates(exe: &Path, development: bool) -> Vec<PathBuf> {
    // Only our own framework-dependent assembly ships; Microsoft's parts are
    // downloaded on demand (see `components`).
    let name = super::components::HELPER_DLL;
    let Some(folder) = exe.parent() else {
        return Vec::new();
    };
    let mut found = Vec::new();
    // `Contents/Resources`, beside the folder of the bundled command-line
    // tools: build-app.sh says why it is not in there with them.
    if let Some(helpers) = crate::tool_discovery::bundled_tools_dir_for(exe) {
        found.push(helpers.with_file_name("Resources").join("dacfx").join(name));
    }
    found.push(folder.join("dacfx").join(name));
    if development {
        found.extend(
            folder
                .ancestors()
                .take(4)
                .map(|dir| dir.join("dacfx-host").join(name)),
        );
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dacpac::DacpacErrorKind;

    #[test]
    fn looks_in_the_bundle_then_next_to_the_program() {
        let exe = Path::new("/Applications/SQLLY.app/Contents/MacOS/SQLLY");
        let shipped = candidates(exe, false);
        assert_eq!(shipped.len(), 2);
        assert!(shipped[0].starts_with("/Applications/SQLLY.app/Contents/Resources/dacfx"));
        assert!(shipped[1].starts_with("/Applications/SQLLY.app/Contents/MacOS/dacfx"));
    }

    #[cfg(unix)]
    #[test]
    fn a_program_started_through_a_link_finds_its_helper() {
        let dir = tempfile::tempdir().expect("folder");
        let app = dir.path().join("app");
        std::fs::create_dir_all(app.join("dacfx")).expect("folder");
        std::fs::write(app.join("SQLLY"), "").expect("program");
        std::fs::write(app.join("dacfx/sqlly-dacfx.dll"), "").expect("helper");
        let link = dir.path().join("sqlly");
        std::os::unix::fs::symlink(app.join("SQLLY"), &link).expect("link");
        assert_eq!(
            find_host(&link, false),
            Some(
                app.canonicalize()
                    .expect("real path")
                    .join("dacfx/sqlly-dacfx.dll")
            )
        );
    }

    #[test]
    fn only_development_builds_look_in_the_build_folder() {
        let exe = Path::new("/src/client/target/debug/deps/app");
        let development = candidates(exe, true);
        assert!(
            development
                .iter()
                .any(|path| path.starts_with("/src/client/target/dacfx-host"))
        );
        assert!(
            !candidates(exe, false)
                .iter()
                .any(|path| path.starts_with("/src/client/target/dacfx-host"))
        );
    }

    #[tokio::test]
    async fn a_missing_program_is_a_component_failure() {
        let host = HostProcess::new(PathBuf::from("/nonexistent/sqlly-dacfx"));
        let error = host
            .run("{}", &CancelFlag::default(), Duration::ZERO, &mut |_| {})
            .await
            .expect_err("cannot start");
        assert_eq!(error.kind, DacpacErrorKind::ComponentFailed);
    }

    #[cfg(unix)]
    mod process {
        use super::*;

        fn script(folder: &Path, body: &str) -> HostProcess {
            let path = folder.join("helper.sh");
            std::fs::write(&path, format!("{body}\n")).expect("write");
            // The shell reads the file; running it directly can fail with
            // "Text file busy" when another test starts a program while this
            // one still has the file open for writing.
            HostProcess {
                args: vec![path.into()],
                ..HostProcess::new(PathBuf::from("/bin/sh"))
            }
        }

        #[tokio::test]
        async fn the_request_goes_in_and_the_lines_come_out() {
            let folder = tempfile::tempdir().expect("tempdir");
            let host = script(
                folder.path(),
                "read line; echo \"got $line\"; echo oops >&2",
            );
            let mut lines = Vec::new();
            let exit = host
                .run(
                    "hello",
                    &CancelFlag::default(),
                    Duration::from_secs(5),
                    &mut |line| lines.push(line),
                )
                .await
                .expect("runs");
            assert_eq!(lines, ["got hello"]);
            assert_eq!(exit.stderr, "oops");
            assert!(!exit.killed);
        }

        #[tokio::test]
        async fn cancel_is_asked_for_first() {
            let folder = tempfile::tempdir().expect("tempdir");
            let host = script(folder.path(), "read a; read b; echo \"$b\"");
            let cancel = CancelFlag::new(AtomicBool::new(true));
            let mut lines = Vec::new();
            let exit = host
                .run("x", &cancel, Duration::from_secs(30), &mut |line| {
                    lines.push(line)
                })
                .await
                .expect("runs");
            assert_eq!(lines, ["{\"cancel\":true}"]);
            assert!(!exit.killed);
        }

        #[tokio::test]
        async fn a_helper_that_ignores_cancel_is_killed() {
            let folder = tempfile::tempdir().expect("tempdir");
            let host = script(folder.path(), "exec sleep 600");
            let cancel = CancelFlag::new(AtomicBool::new(true));
            let exit = tokio::time::timeout(
                Duration::from_secs(20),
                host.run("x", &cancel, Duration::from_millis(50), &mut |_| {}),
            )
            .await
            .expect("does not hang")
            .expect("runs");
            assert!(exit.killed);
        }
    }
}
