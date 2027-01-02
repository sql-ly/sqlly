//! Installing and removing a job with the OS scheduler. Everything that
//! decides what to write is in `render.rs`; this file only writes the files
//! and runs the scheduler's own command, and is not run by tests.

use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};

use chrono::{DateTime, Utc};

use super::cron::Cron;
use super::render::{self, Command};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Backend {
    Launchd,
    Systemd,
    Cron,
    Schtasks,
}

impl std::str::FromStr for Backend {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        match text {
            "launchd" => Ok(Backend::Launchd),
            "systemd" => Ok(Backend::Systemd),
            "cron" => Ok(Backend::Cron),
            "schtasks" => Ok(Backend::Schtasks),
            other => Err(format!("unknown scheduler '{other}'")),
        }
    }
}

impl Backend {
    pub const NAMES: [&'static str; 4] = ["launchd", "systemd", "cron", "schtasks"];

    pub fn detect() -> Backend {
        if cfg!(target_os = "macos") {
            Backend::Launchd
        } else if cfg!(target_os = "windows") {
            Backend::Schtasks
        } else if systemd_user_available() {
            Backend::Systemd
        } else {
            Backend::Cron
        }
    }

    pub fn describe(self) -> &'static str {
        match self {
            Backend::Launchd => "a launchd agent; it runs while you are logged in to this Mac",
            Backend::Systemd => {
                "a systemd user timer; it runs while you are logged in, or whenever this computer is on once lingering is enabled"
            }
            Backend::Cron => "your crontab; it runs while this computer is on",
            Backend::Schtasks => "Task Scheduler; it runs while you are logged in to this PC",
        }
    }
}

/// The prefixes that keep one kind of job's entries apart from the others in
/// every scheduler.
#[derive(Debug, Clone, Copy)]
pub struct Names {
    /// launchd label.
    pub label: &'static str,
    /// systemd unit and crontab tag.
    pub unit: &'static str,
    /// Task Scheduler path.
    pub task: &'static str,
}

impl Names {
    fn label(&self, id: &str) -> String {
        format!("{}.{id}", self.label)
    }

    fn unit(&self, id: &str) -> String {
        format!("{}-{id}", self.unit)
    }

    fn task(&self, id: &str) -> String {
        format!("{} {id}", self.task)
    }

    /// The comment that ends the job's crontab line.
    pub fn marker(&self, id: &str) -> String {
        format!("# {}:{id}", self.unit)
    }
}

/// One entry for the OS scheduler.
#[derive(Debug, Clone)]
pub struct OsJob {
    pub names: Names,
    /// Letters, digits, `-` and `_` only: it becomes part of file names.
    pub id: String,
    pub description: String,
    pub cron: Cron,
    /// IANA zone; `None` is the machine's own.
    pub tz: Option<String>,
    /// Start every minute whatever the scheduler could express: `tick` works
    /// the due time out itself.
    pub every_minute: bool,
    pub created_at: DateTime<Utc>,
    /// Started at the job's own times.
    pub run: Command,
    /// Started every minute where the scheduler cannot express the times.
    pub tick: Command,
    /// macOS: also start at login, to catch up on what was missed while the
    /// computer was off. Only for a command that checks the time itself.
    pub run_at_load: bool,
    /// Windows ends the task after this long.
    pub limit_hours: u64,
}

fn systemd_user_available() -> bool {
    std::env::var_os("XDG_RUNTIME_DIR").is_some()
        && Process::new("systemctl")
            .args(["--user", "--version"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
}

/// Whether systemd keeps this user's timers running after logout
/// (`loginctl` lingering); `None` when it cannot be told.
pub fn lingering() -> Option<bool> {
    let user = std::env::var("USER").ok()?;
    let out = Process::new("loginctl")
        .args(["show-user", &user, "--property=Linger", "--value"])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim() == "yes")
}

/// Keep this user's timers running after logout. Only on the user's own
/// request (`--enable-linger`); polkit may ask for a password.
pub fn enable_lingering() -> Result<(), String> {
    run("loginctl", &["enable-linger"], None).map(|_| ())
}

/// The machine's own time zone name, when it can be told.
pub fn system_zone() -> Option<String> {
    if let Ok(tz) = std::env::var("TZ") {
        let tz = tz.trim_start_matches(':').to_string();
        if tz.parse::<chrono_tz::Tz>().is_ok() {
            return Some(tz);
        }
    }
    let target = std::fs::read_link("/etc/localtime").ok()?;
    let text = target.to_string_lossy();
    let at = text.find("zoneinfo/")?;
    let name = text[at + "zoneinfo/".len()..].to_string();
    name.parse::<chrono_tz::Tz>().is_ok().then_some(name)
}

/// Whether `tz` differs from the machine's zone, so calendar-based schedulers
/// must start the job every minute instead.
pub fn foreign_zone(tz: Option<&str>) -> bool {
    tz.is_some_and(|tz| system_zone().as_deref() != Some(tz))
}

fn launch_agents() -> Result<PathBuf, String> {
    dirs::home_dir()
        .map(|h| h.join("Library").join("LaunchAgents"))
        .ok_or_else(|| "no home directory".to_string())
}

fn systemd_dir() -> Result<PathBuf, String> {
    dirs::config_dir()
        .map(|c| c.join("systemd").join("user"))
        .ok_or_else(|| "no config directory".to_string())
}

fn run(program: &str, args: &[&str], stdin: Option<&str>) -> Result<String, String> {
    use std::io::Write;
    let mut child = Process::new(program)
        .args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run {program}: {e}"))?;
    if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
        pipe.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
    }
    let output = child.wait_with_output().map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(format!(
            "{program} {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn write(path: &Path, text: &str) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    std::fs::write(path, text).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// The files (or crontab line) a job installs, rendered, with where they go.
pub fn rendered(
    job: &OsJob,
    backend: Backend,
    logs: &Path,
) -> Result<Vec<(String, String)>, String> {
    let ticks = job.every_minute || foreign_zone(job.tz.as_deref());
    let names = job.names;
    let command_for = |tick: bool| if tick { &job.tick } else { &job.run };
    Ok(match backend {
        Backend::Launchd => {
            let trigger = render::launchd_trigger(&job.cron, ticks);
            let command = command_for(matches!(trigger, render::Trigger::Tick));
            let log = logs.join(format!("{}.log", job.id));
            let label = names.label(&job.id);
            let path = launch_agents()?.join(format!("{label}.plist"));
            vec![(
                path.display().to_string(),
                render::launchd_plist(
                    &label,
                    command,
                    &trigger,
                    &log.to_string_lossy(),
                    job.run_at_load,
                ),
            )]
        }
        Backend::Systemd => {
            let dir = systemd_dir()?;
            let unit = names.unit(&job.id);
            // systemd takes the zone itself, so only `every_minute` ticks.
            let (on_calendar, command) = if job.every_minute {
                (vec!["*-*-* *:*:00".to_string()], &job.tick)
            } else {
                (
                    render::systemd_on_calendar(&job.cron, job.tz.as_deref()),
                    &job.run,
                )
            };
            vec![
                (
                    dir.join(format!("{unit}.service")).display().to_string(),
                    render::systemd_service(&job.description, command),
                ),
                (
                    dir.join(format!("{unit}.timer")).display().to_string(),
                    render::systemd_timer(
                        &format!("Schedule for {}", job.description),
                        &format!("{unit}.service"),
                        &on_calendar,
                    ),
                ),
            ]
        }
        Backend::Cron => vec![(
            "crontab".to_string(),
            render::crontab_line(
                (!ticks).then_some(&job.cron),
                command_for(ticks),
                &names.marker(&job.id),
            ),
        )],
        Backend::Schtasks => {
            let trigger = render::schtasks_trigger(&job.cron, ticks);
            let command = command_for(matches!(trigger, render::Trigger::Tick));
            vec![(
                names.task(&job.id),
                render::schtasks_xml(
                    &job.description,
                    command,
                    &trigger,
                    &job.created_at.format("%Y-%m-%d").to_string(),
                    job.limit_hours,
                ),
            )]
        }
    })
}

/// The user's crontab, empty when there is none. Any other failure is an
/// error: writing back over a crontab that could not be read would lose it.
fn current_crontab() -> Result<String, String> {
    match run("crontab", &["-l"], None) {
        Ok(text) => Ok(text),
        Err(error) if error.to_ascii_lowercase().contains("no crontab for") => Ok(String::new()),
        Err(error) => Err(error),
    }
}

pub fn install(job: &OsJob, backend: Backend, logs: &Path) -> Result<(), String> {
    let files = rendered(job, backend, logs)?;
    match backend {
        Backend::Launchd => {
            let (path, text) = &files[0];
            write(Path::new(path), text)?;
            let _ = run("launchctl", &["unload", path], None);
            run("launchctl", &["load", "-w", path], None)?;
        }
        Backend::Systemd => {
            for (path, text) in &files {
                write(Path::new(path), text)?;
            }
            run("systemctl", &["--user", "daemon-reload"], None)?;
            let timer = format!("{}.timer", job.names.unit(&job.id));
            run("systemctl", &["--user", "enable", "--now", &timer], None)?;
        }
        Backend::Cron => {
            let existing = current_crontab()?;
            let updated =
                render::crontab_with(&existing, &job.names.marker(&job.id), Some(&files[0].1));
            run("crontab", &["-"], Some(&updated))?;
        }
        Backend::Schtasks => {
            let xml = &files[0].1;
            let path = std::env::temp_dir().join(format!(
                "sqlly-{}-{}.xml",
                job.id,
                Utc::now().timestamp()
            ));
            let mut bytes = vec![0xFF, 0xFE];
            for unit in xml.encode_utf16() {
                bytes.extend_from_slice(&unit.to_le_bytes());
            }
            std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
            let result = run(
                "schtasks",
                &[
                    "/Create",
                    "/TN",
                    &job.names.task(&job.id),
                    "/XML",
                    &path.to_string_lossy(),
                    "/F",
                ],
                None,
            );
            let _ = std::fs::remove_file(&path);
            result?;
        }
    }
    Ok(())
}

pub fn uninstall(names: Names, id: &str, backend: Backend) -> Result<(), String> {
    match backend {
        Backend::Launchd => {
            let path = launch_agents()?.join(format!("{}.plist", names.label(id)));
            let _ = run("launchctl", &["unload", &path.to_string_lossy()], None);
            let _ = std::fs::remove_file(path);
        }
        Backend::Systemd => {
            let unit = names.unit(id);
            let _ = run(
                "systemctl",
                &["--user", "disable", "--now", &format!("{unit}.timer")],
                None,
            );
            let dir = systemd_dir()?;
            for ext in ["service", "timer"] {
                let _ = std::fs::remove_file(dir.join(format!("{unit}.{ext}")));
            }
            let _ = run("systemctl", &["--user", "daemon-reload"], None);
        }
        Backend::Cron => {
            let existing = current_crontab()?;
            let updated = render::crontab_with(&existing, &names.marker(id), None);
            run("crontab", &["-"], Some(&updated))?;
        }
        Backend::Schtasks => {
            run("schtasks", &["/Delete", "/TN", &names.task(id), "/F"], None)?;
        }
    }
    Ok(())
}
