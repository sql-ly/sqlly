//! Quitting while DuckDB is busy on another thread must end the process
//! normally. Each run is a child process (this test program, asked for
//! [`child`]) whose threads keep DuckDB parsing while its main thread exits.
#![cfg(unix)]

use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

const HOW: &str = "SQLLY_TEST_EXIT_HOW";
const RUNS: usize = 60;

/// Not a test of its own: does nothing unless started by [`run`].
#[test]
fn child() {
    let Ok(how) = std::env::var(HOW) else {
        return;
    };
    let (ready, is_ready) = std::sync::mpsc::channel();
    for _ in 0..4 {
        let ready = ready.clone();
        std::thread::spawn(move || {
            let conn = duckdb::Connection::open_in_memory().unwrap();
            conn.execute_batch("SELECT 1").unwrap();
            ready.send(()).unwrap();
            loop {
                let _ = conn.prepare("SELECT a, count(*) FROM (SELECT 1 AS a) t GROUP BY a");
            }
        });
    }
    for _ in 0..4 {
        is_ready.recv().unwrap();
    }
    std::thread::sleep(Duration::from_millis(20));
    match how.as_str() {
        "now" => sqlly_gpui::leave::now(7),
        #[cfg(target_os = "macos")]
        "handler" => sqlly_gpui::leave::skip_cleanup_on_exit(),
        "cleanup" => {}
        other => panic!("unknown way to exit: {other}"),
    }
    std::process::exit(0);
}

fn run(how: &str) -> Vec<ExitStatus> {
    (0..RUNS)
        .map(|_| {
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "child"])
                .env(HOW, how)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                if let Some(status) = child.try_wait().unwrap() {
                    return status;
                }
                if Instant::now() > deadline {
                    child.kill().unwrap();
                    child.wait().unwrap();
                    panic!("a child process did not end ({how})");
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        })
        .collect()
}

#[cfg(target_os = "macos")]
#[test]
fn quitting_on_macos_never_crashes_while_duckdb_works() {
    for status in run("handler") {
        assert_eq!(status.code(), Some(0), "{status}");
    }
}

#[test]
fn leaving_now_never_crashes_and_keeps_the_exit_code() {
    for status in run("now") {
        assert_eq!(status.code(), Some(7), "{status}");
    }
}

/// Shows that the runs above would notice the crash. Ignored because it
/// depends on DuckDB's bug: once this fails, `leave.rs` may be unnecessary.
#[test]
#[ignore = "expects DuckDB to crash"]
fn the_normal_cleanup_does_crash() {
    let crashed = run("cleanup").iter().filter(|s| !s.success()).count();
    println!("{crashed} of {RUNS} runs crashed");
    assert!(crashed > 0, "none of {RUNS} runs crashed");
}
