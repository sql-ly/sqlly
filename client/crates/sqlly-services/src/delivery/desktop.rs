//! A notification on this computer's own desktop.

use crate::jobs::render::xml_escape;

/// A program, its arguments and extra environment variables to run.
pub struct DesktopCommand {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

/// Environment variables the Windows toast script reads its text from.
const TOAST_TITLE_VAR: &str = "SQLLY_TOAST_TITLE";
const TOAST_BODY_VAR: &str = "SQLLY_TOAST_BODY";

/// The Windows toast: a fixed script that reads the (XML-escaped) title and
/// body from environment variables, so no job text is ever parsed as
/// PowerShell (which also treats U+2018–U+201B as quotes).
pub fn windows_toast_command(title: &str, body: &str) -> DesktopCommand {
    let script = format!(
        "[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] > $null; \
         $x = New-Object Windows.Data.Xml.Dom.XmlDocument; \
         $x.LoadXml('<toast><visual><binding template=\"ToastGeneric\"><text>' + $env:{TOAST_TITLE_VAR} + '</text><text>' + $env:{TOAST_BODY_VAR} + '</text></binding></visual></toast>'); \
         [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('SQLLY').Show([Windows.UI.Notifications.ToastNotification]::new($x))"
    );
    DesktopCommand {
        program: "powershell".into(),
        args: vec![
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-Command".into(),
            script,
        ],
        env: vec![
            (TOAST_TITLE_VAR.into(), xml_escape(title)),
            (TOAST_BODY_VAR.into(), xml_escape(body)),
        ],
    }
}

/// A command line that shows a desktop notification on this OS.
pub fn desktop_command(title: &str, body: &str) -> Option<DesktopCommand> {
    if cfg!(target_os = "macos") {
        let quote = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""));
        Some(DesktopCommand {
            program: "osascript".into(),
            args: vec![
                "-e".into(),
                format!(
                    "display notification {} with title {}",
                    quote(body),
                    quote(title)
                ),
            ],
            env: Vec::new(),
        })
    } else if cfg!(target_os = "windows") {
        Some(windows_toast_command(title, body))
    } else if cfg!(target_os = "linux") {
        Some(DesktopCommand {
            program: "notify-send".into(),
            args: vec![
                "--app-name=SQLLY".into(),
                "--".into(),
                title.into(),
                body.into(),
            ],
            env: Vec::new(),
        })
    } else {
        None
    }
}

/// Show the notification; an error when the system's own tool refused.
pub async fn notify(title: &str, body: &str) -> Result<(), String> {
    let Some(DesktopCommand { program, args, env }) = desktop_command(title, body) else {
        return Err("this system has no desktop notifications".into());
    };
    let status = tokio::process::Command::new(&program)
        .args(&args)
        .envs(env)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await;
    if status.is_ok_and(|s| s.success()) {
        Ok(())
    } else {
        Err(format!("desktop notification via {program} failed"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_commands_escape_quotes() {
        if let Some(DesktopCommand { program, args, .. }) = desktop_command("SQLLY: \"Q4\"", "a\\b")
        {
            assert!(!program.is_empty());
            let joined = args.join(" ");
            if cfg!(target_os = "macos") {
                assert!(joined.contains("\\\"Q4\\\""), "{joined}");
                assert!(joined.contains("a\\\\b"), "{joined}");
            }
        }
    }

    #[test]
    fn windows_toasts_never_put_notebook_text_in_the_script() {
        let hostile = "Q4\u{2019}); Remove-Item -Recurse C:\\; #";
        for quote in ['\'', '\u{2018}', '\u{2019}', '\u{201A}', '\u{201B}'] {
            let title = format!("SQLLY: x{quote}); calc; #");
            let cmd = windows_toast_command(&title, hostile);
            let script = cmd.args.last().unwrap();
            assert!(!script.contains("calc"), "{script}");
            assert!(!script.contains("Remove-Item"), "{script}");
            assert!(!script.contains(quote) || quote == '\'', "{script}");
            let (_, sent_title) = &cmd.env[0];
            assert!(sent_title.contains("calc"));
            assert!(!sent_title.contains('<') && !sent_title.contains('\''));
        }
        let cmd = windows_toast_command("<b>&", "x");
        assert_eq!(cmd.env[0].1, "&lt;b&gt;&amp;");
    }
}
