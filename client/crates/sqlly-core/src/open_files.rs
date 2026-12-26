//! The number of files a process may have open. Every database connection is
//! one of them, and macOS allows a program only 256 unless it asks for more.

/// macOS refuses an unlimited value, and some programs we start walk through
/// every number up to the limit.
const ENOUGH: u64 = 10_240;

/// The soft limit to set, or `None` to leave it alone. `None` as a limit means
/// unlimited.
fn target(soft: Option<u64>, hard: Option<u64>) -> Option<u64> {
    let wanted = hard.map_or(ENOUGH, |hard| hard.min(ENOUGH));
    soft.filter(|soft| *soft < wanted).map(|_| wanted)
}

/// Raise the soft limit as far as the hard one allows, up to [`ENOUGH`]. Call
/// it once at startup, as soon as logging works. Programs started later
/// inherit the limit. Does nothing on Windows and in a browser.
pub fn raise_open_file_limit() {
    #[cfg(unix)]
    {
        use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
        let now = getrlimit(Resource::Nofile);
        let Some(wanted) = target(now.current, now.maximum) else {
            return;
        };
        let new = Rlimit {
            current: Some(wanted),
            maximum: now.maximum,
        };
        match setrlimit(Resource::Nofile, new) {
            Ok(()) => {
                tracing::debug!(from = ?now.current, to = wanted, "raised the open-file limit")
            }
            Err(error) => tracing::warn!(
                limit = ?now.current,
                wanted,
                %error,
                "could not raise the open-file limit; many open connections may fail"
            ),
        }
    }
}

/// How far this process may raise its own limit. `None` when there is no end,
/// or no such limit.
pub fn hard_open_file_limit() -> Option<u64> {
    #[cfg(unix)]
    {
        rustix::process::getrlimit(rustix::process::Resource::Nofile).maximum
    }
    #[cfg(not(unix))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_limit_goes_up_to_the_hard_one_and_never_down() {
        for (soft, hard, want) in [
            (Some(256), None, Some(10_240)),
            (Some(256), Some(1_024), Some(1_024)),
            (Some(256), Some(10_240), Some(10_240)),
            (Some(256), Some(1_048_576), Some(10_240)),
            (Some(256), Some(256), None),
            (Some(10_240), None, None),
            (Some(65_536), Some(1_048_576), None),
            (None, None, None),
        ] {
            assert_eq!(target(soft, hard), want, "{soft:?} of {hard:?}");
        }
    }

    /// In a process of its own: the limit belongs to the whole process.
    #[cfg(unix)]
    #[test]
    fn a_process_can_open_more_files_afterwards() {
        const CHILD: &str = "SQLLY_TEST_OPEN_FILES_CHILD";
        let open = || -> Vec<std::fs::File> {
            (0..300)
                .map_while(|_| std::fs::File::open("/dev/null").ok())
                .collect()
        };
        if std::env::var_os(CHILD).is_some() {
            assert!(open().len() < 256, "the test did not start low");
            raise_open_file_limit();
            let now = rustix::process::getrlimit(rustix::process::Resource::Nofile);
            assert_eq!((now.current, now.maximum), (Some(2_048), Some(2_048)));
            assert_eq!(open().len(), 300);
            assert_eq!(hard_open_file_limit(), Some(2_048));
            println!("raised");
            return;
        }
        let output = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                "ulimit -Sn 256 && ulimit -Hn 2048 && exec \"$0\" \"$@\"",
            ])
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", "--nocapture"])
            .arg("open_files::tests::a_process_can_open_more_files_afterwards")
            .env(CHILD, "1")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && said.contains("raised"),
            "{output:?}"
        );
    }
}
