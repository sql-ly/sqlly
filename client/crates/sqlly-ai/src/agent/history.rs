use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobHistoryEntry {
    pub instance_id: i32,
    pub job_id: uuid::Uuid,
    pub job_name: String,
    pub step_id: i32,
    pub step_name: String,
    pub run_status: RunStatus,
    pub run_date: chrono::NaiveDateTime,
    pub run_duration: i32,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunStatus {
    Failed = 0,
    Succeeded = 1,
    Retry = 2,
    Canceled = 3,
    InProgress = 4,
    Unknown = 5,
}

impl RunStatus {
    /// Read a `run_status` / `last_run_outcome` code. Unlisted codes, and 5,
    /// are [`RunStatus::Unknown`].
    pub fn from_code(code: i32) -> RunStatus {
        match code {
            0 => RunStatus::Failed,
            1 => RunStatus::Succeeded,
            2 => RunStatus::Retry,
            3 => RunStatus::Canceled,
            4 => RunStatus::InProgress,
            _ => RunStatus::Unknown,
        }
    }

    pub fn code(self) -> i32 {
        self as i32
    }
}

/// Decode msdb's integer date (`yyyymmdd`) and time (`hhmmss`) pair. A zero
/// date is msdb's "none" (never ran, nothing scheduled), so it is `None`,
/// like any pair that is not a real date and time.
pub fn agent_datetime(date: i32, time: i32) -> Option<chrono::NaiveDateTime> {
    if date <= 0 || time < 0 {
        return None;
    }
    let day = chrono::NaiveDate::from_ymd_opt(
        date / 10_000,
        (date / 100 % 100) as u32,
        (date % 100) as u32,
    )?;
    day.and_hms_opt(
        (time / 10_000) as u32,
        (time / 100 % 100) as u32,
        (time % 100) as u32,
    )
}

/// Decode msdb's integer run duration (`hhmmss`) into seconds. The hours are
/// everything above the last four digits, so a run longer than a day decodes
/// too: `260304` is 26 hours, 3 minutes and 4 seconds.
pub fn agent_duration_seconds(duration: i32) -> i64 {
    let duration = i64::from(duration.max(0));
    duration / 10_000 * 3_600 + duration / 100 % 100 * 60 + duration % 100
}

/// `hh:mm:ss`, with the hours growing past 24 rather than turning into days.
pub fn format_agent_duration(seconds: i64) -> String {
    let seconds = seconds.max(0);
    format!(
        "{:02}:{:02}:{:02}",
        seconds / 3_600,
        seconds / 60 % 60,
        seconds % 60
    )
}

/// The most history rows one load shows.
pub const HISTORY_ROW_CAP: usize = 500;

/// Which history rows to read. The default is every job and every result.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HistoryFilter {
    pub job_id: Option<String>,
    pub status: Option<RunStatus>,
}

pub struct JobHistoryReader;

impl JobHistoryReader {
    pub fn history_query(job_id: Option<&str>) -> String {
        Self::filtered_history_query(&HistoryFilter {
            job_id: job_id.map(str::to_string),
            status: None,
        })
    }

    /// Newest first. Reads one row past [`HISTORY_ROW_CAP`], so the caller can
    /// tell a full page from a cut one.
    pub fn filtered_history_query(filter: &HistoryFilter) -> String {
        let mut conditions = Vec::new();
        if let Some(job_id) = &filter.job_id {
            conditions.push(format!("h.job_id = {}", quote_literal(job_id)));
        }
        if let Some(status) = filter.status {
            conditions.push(format!("h.run_status = {}", status.code()));
        }
        let conditions = if conditions.is_empty() {
            String::new()
        } else {
            format!("WHERE {} ", conditions.join(" AND "))
        };
        format!(
            "SELECT TOP ({}) h.instance_id, CONVERT(nvarchar(36), h.job_id) AS job_id, \
             j.name AS job_name, h.step_id, h.step_name, h.run_status, h.run_date, h.run_time, \
             h.run_duration, h.retries_attempted, h.message \
             FROM msdb.dbo.sysjobhistory h \
             INNER JOIN msdb.dbo.sysjobs j ON h.job_id = j.job_id \
             {conditions}ORDER BY h.instance_id DESC",
            HISTORY_ROW_CAP + 1
        )
    }

    /// The same history through `sp_help_jobhistory`, which the SQLAgent
    /// roles may run although they cannot read the tables. Newest first is
    /// the procedure's default order.
    pub fn filtered_history_procedure(filter: &HistoryFilter) -> String {
        let mut sql = "EXEC msdb.dbo.sp_help_jobhistory @mode = N'FULL'".to_string();
        if let Some(job_id) = &filter.job_id {
            sql.push_str(&format!(", @job_id = {}", quote_literal(job_id)));
        }
        if let Some(status) = filter.status {
            sql.push_str(&format!(", @run_status = {}", status.code()));
        }
        sql.push(';');
        sql
    }
}

fn quote_literal(value: &str) -> String {
    format!("N'{}'", value.replace('\'', "''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_query_escapes_job_id_literal() {
        let sql = JobHistoryReader::history_query(Some("abc'def"));
        assert!(sql.contains("WHERE h.job_id = N'abc''def'"));
    }

    #[test]
    fn dates_and_times_decode_and_zero_means_none() {
        let when = agent_datetime(20261224, 20305).unwrap();
        assert_eq!(when.to_string(), "2026-12-24 02:03:05");
        assert_eq!(
            agent_datetime(20261224, 0).unwrap().to_string(),
            "2026-12-24 00:00:00"
        );
        assert_eq!(agent_datetime(0, 0), None);
        assert_eq!(agent_datetime(20261324, 0), None);
        assert_eq!(agent_datetime(20261224, 250000), None);
        assert_eq!(agent_datetime(20261224, -1), None);
    }

    #[test]
    fn durations_decode_past_a_day() {
        assert_eq!(agent_duration_seconds(0), 0);
        assert_eq!(agent_duration_seconds(130), 90);
        assert_eq!(agent_duration_seconds(260304), 26 * 3_600 + 3 * 60 + 4);
        assert_eq!(agent_duration_seconds(-5), 0);
        for (encoded, shown) in [
            (10203, "01:02:03"),
            (260304, "26:03:04"),
            (1000000, "100:00:00"),
        ] {
            assert_eq!(
                format_agent_duration(agent_duration_seconds(encoded)),
                shown
            );
        }
    }

    #[test]
    fn run_status_codes_round_trip() {
        for code in 0..=5 {
            assert_eq!(RunStatus::from_code(code).code(), code);
        }
        assert_eq!(RunStatus::from_code(9), RunStatus::Unknown);
    }

    #[test]
    fn history_filters_combine_and_stay_newest_first() {
        let all = JobHistoryReader::filtered_history_query(&HistoryFilter::default());
        assert!(all.starts_with("SELECT TOP (501) "), "{all}");
        assert!(!all.contains("WHERE"), "{all}");
        assert!(all.ends_with("ORDER BY h.instance_id DESC"), "{all}");
        let filter = HistoryFilter {
            job_id: Some("a'b".into()),
            status: Some(RunStatus::Failed),
        };
        let some = JobHistoryReader::filtered_history_query(&filter);
        assert!(
            some.contains("WHERE h.job_id = N'a''b' AND h.run_status = 0 ORDER BY"),
            "{some}"
        );
        assert_eq!(
            JobHistoryReader::filtered_history_procedure(&filter),
            "EXEC msdb.dbo.sp_help_jobhistory @mode = N'FULL', @job_id = N'a''b', @run_status = 0;"
        );
    }
}
