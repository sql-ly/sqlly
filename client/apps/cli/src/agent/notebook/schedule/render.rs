//! What a notebook job is called in the OS schedulers and which command it
//! starts. The renderers are shared (`sqlly_services::jobs::render`).

use sqlly_services::jobs::install::Names;
pub use sqlly_services::jobs::render::*;

pub const NAMES: Names = Names {
    label: "app.sqlly.notebook",
    unit: "sqlly-notebook",
    task: "SQLLY\\Notebook",
};

pub fn run_job(program: &str, job_id: &str) -> Command {
    Command {
        program: program.to_string(),
        args: ["notebook", "schedule", "run-now", job_id, "--scheduled"]
            .map(String::from)
            .to_vec(),
    }
}

pub fn tick(program: &str) -> Command {
    Command {
        program: program.to_string(),
        args: ["notebook", "schedule", "tick"].map(String::from).to_vec(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_services::jobs::cron::Cron;
    use sqlly_testkit::golden::GoldenTest;
    use std::path::{Path, PathBuf};

    const EXE: &str = "/Applications/SQLLY.app/Contents/MacOS/sqlly";

    fn golden(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("golden")
            .join("notebook")
            .join(name)
    }

    fn check(actual: &str, name: &str) {
        assert!(
            GoldenTest::compare(actual, golden(name)).unwrap(),
            "{name} changed:\n{actual}"
        );
    }

    fn cron(text: &str) -> Cron {
        Cron::parse(text).unwrap()
    }

    #[test]
    fn launchd_calendar_for_weekday_mornings() {
        let trigger = launchd_trigger(&cron("30 7 * * 1-5"), false);
        let Trigger::Calendar(entries) = &trigger else {
            panic!("expected a calendar");
        };
        assert_eq!(entries.len(), 5);
        let plist = launchd_plist(
            "app.sqlly.notebook.j_demo",
            &run_job(EXE, "j_demo"),
            &trigger,
            "/Users/me/Library/Application Support/SQLLY/Notebooks/logs/j_demo.log",
            false,
        );
        check(&plist, "launchd-weekday.plist");
    }

    #[test]
    fn launchd_ticks_for_other_zones_and_anded_days() {
        assert_eq!(launchd_trigger(&cron("0 9 * * *"), true), Trigger::Tick);
        assert_eq!(launchd_trigger(&cron("0 9 */2 * 1"), false), Trigger::Tick);
        assert_eq!(launchd_trigger(&cron("* * * * *"), false), Trigger::Tick);
        // OR'd day rules become separate entries.
        let Trigger::Calendar(entries) = launchd_trigger(&cron("0 0 13 * 5"), false) else {
            panic!();
        };
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].get("Day"), Some(&13));
        assert_eq!(entries[1].get("Weekday"), Some(&5));
        let plist = launchd_plist("x", &tick(EXE), &Trigger::Tick, "/tmp/x.log", false);
        check(&plist, "launchd-tick.plist");
    }

    #[test]
    fn systemd_units_with_zone_and_or_days() {
        let on = systemd_on_calendar(&cron("0 6 1,15 * mon"), Some("Europe/London"));
        assert_eq!(
            on,
            vec![
                "*-*-01,15 06:00:00 Europe/London".to_string(),
                "Mon *-*-* 06:00:00 Europe/London".to_string()
            ]
        );
        assert_eq!(
            systemd_on_calendar(&cron("*/15 9-17 * * 1-5"), None),
            vec!["Mon,Tue,Wed,Thu,Fri *-*-* 09,10,11,12,13,14,15,16,17:00,15,30,45:00".to_string()]
        );
        let service = systemd_service(
            "SQLLY notebook job j_demo (Revenue 100%)",
            &run_job("/opt/sqlly/bin/sqlly", "j_demo"),
        );
        let timer = systemd_timer(
            "Schedule for SQLLY notebook job j_demo",
            "sqlly-notebook-j_demo.service",
            &on,
        );
        check(
            &format!("{service}\n# ---- timer ----\n{timer}"),
            "systemd-units.txt",
        );
    }

    #[test]
    fn crontab_lines_are_tagged_and_replaceable() {
        let marker = NAMES.marker("j_demo");
        let line = crontab_line(
            Some(&cron("0 7 * * 1-5")),
            &run_job("/opt/it's/sqlly", "j_demo"),
            &marker,
        );
        assert_eq!(
            line,
            "0 7 * * 1-5 '/opt/it'\\''s/sqlly' 'notebook' 'schedule' 'run-now' 'j_demo' '--scheduled' # sqlly-notebook:j_demo"
        );
        let ticking = crontab_line(None, &tick("/opt/sqlly"), &marker);
        assert!(ticking.starts_with("* * * * * '/opt/sqlly' 'notebook' 'schedule' 'tick'"));
        let existing = "MAILTO=me\n0 1 * * * backup\n5 5 * * * old # sqlly-notebook:j_demo\n";
        let replaced = crontab_with(existing, &marker, Some(&line));
        assert_eq!(replaced.lines().count(), 3);
        assert!(replaced.ends_with("# sqlly-notebook:j_demo\n"));
        assert_eq!(
            crontab_with(existing, &marker, None),
            "MAILTO=me\n0 1 * * * backup\n"
        );
    }

    #[test]
    fn task_scheduler_weekly_monthly_and_tick() {
        let weekly = schtasks_trigger(&cron("30 7 * * 1-5"), false);
        let xml = schtasks_xml(
            "SQLLY notebook job j_demo: Revenue & Refunds",
            &run_job(r"C:\Program Files\SQLLY\sqlly.exe", "j_demo"),
            &weekly,
            "2026-11-18",
            4,
        );
        check(&xml, "schtasks-weekly.xml");
        let Trigger::Calendar(monthly) = schtasks_trigger(&cron("0 6 1 1,7 *"), false) else {
            panic!();
        };
        assert_eq!(
            monthly[0].days,
            TaskDays::Monthly {
                days: vec![1],
                months: vec![1, 7]
            }
        );
        assert_eq!(schtasks_trigger(&cron("0 6 * 1 1"), false), Trigger::Tick);
        assert_eq!(schtasks_trigger(&cron("0 6 * * *"), true), Trigger::Tick);
        let tick = schtasks_xml("t", &tick("sqlly.exe"), &Trigger::Tick, "2026-11-18", 4);
        check(&tick, "schtasks-tick.xml");
    }
}
