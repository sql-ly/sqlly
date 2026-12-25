//! Saved captures: a JSON file that opens again, and CSV for everything else.

use super::capture::CaptureCounts;
use super::parse::ProfilerEvent;
use super::session::{ProfilerTemplate, ServerFilter};

const FORMAT: &str = "sqlly-profiler-capture";
const VERSION: u32 = 1;
/// Largest capture file SQLly opens.
pub const MAX_CAPTURE_FILE_BYTES: u64 = 512 * 1024 * 1024;

/// A capture on disk. It holds statement text exactly as captured, with any
/// values in it, and no connection details beyond the name shown here.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CaptureFile {
    format: String,
    version: u32,
    /// Name of the connection it was captured on.
    pub connection: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<ProfilerTemplate>,
    #[serde(default)]
    pub filter: ServerFilter,
    /// Events the capture is known to lack.
    #[serde(default)]
    pub missed: u64,
    /// Older events left out because the capture kept only the newest.
    #[serde(default)]
    pub let_go: u64,
    /// Events that arrived but could not be read.
    #[serde(default)]
    pub unreadable: u64,
    pub events: Vec<ProfilerEvent>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureFileError {
    /// Not a SQLly capture.
    NotACapture,
    /// Written by a newer SQLly.
    Newer,
}

impl CaptureFile {
    pub fn new(
        connection: String,
        template: Option<ProfilerTemplate>,
        filter: ServerFilter,
        missed: u64,
        events: Vec<ProfilerEvent>,
    ) -> Self {
        Self {
            format: FORMAT.to_string(),
            version: VERSION,
            connection,
            template,
            filter,
            missed,
            let_go: 0,
            unreadable: 0,
            events,
        }
    }

    /// Everything a capture holds, and what it is known to lack.
    pub fn with_counts(mut self, counts: CaptureCounts) -> Self {
        self.missed = counts.missed;
        self.let_go = counts.let_go;
        self.unreadable = counts.unreadable;
        self
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    pub fn from_json(text: &str) -> Result<Self, CaptureFileError> {
        #[derive(serde::Deserialize)]
        struct Header {
            format: String,
            version: u32,
        }
        let text = text.trim_start_matches('\u{FEFF}');
        let header: Header =
            serde_json::from_str(text).map_err(|_| CaptureFileError::NotACapture)?;
        if header.format != FORMAT {
            return Err(CaptureFileError::NotACapture);
        }
        if header.version > VERSION {
            return Err(CaptureFileError::Newer);
        }
        serde_json::from_str(text).map_err(|_| CaptureFileError::NotACapture)
    }
}

/// Events as CSV, durations in milliseconds. Text that a spreadsheet would
/// run as a formula is prefixed with an apostrophe.
pub fn events_to_csv<'a>(events: impl IntoIterator<Item = &'a ProfilerEvent>) -> String {
    let mut out = String::from(
        "timestamp,event,duration_ms,cpu_ms,logical_reads,physical_reads,writes,rows,\
         session_id,database,application,login,host,object,error_number,text\r\n",
    );
    let number = |value: Option<i64>| value.map_or(String::new(), |n| n.to_string());
    let millis = |value: Option<i64>| {
        value.map_or(String::new(), |us| {
            format!("{}.{:03}", us / 1_000, us.unsigned_abs() % 1_000)
        })
    };
    let text = |value: &str| {
        let guard = if value.starts_with(['=', '+', '-', '@', '\t', '\r']) {
            "'"
        } else {
            ""
        };
        if guard.is_empty() && !value.contains([',', '"', '\n', '\r']) {
            value.to_string()
        } else {
            format!("\"{guard}{}\"", value.replace('"', "\"\""))
        }
    };
    let optional = |value: &Option<String>| value.as_deref().map_or(String::new(), text);
    for event in events {
        let row = [
            text(&event.timestamp),
            text(&event.name),
            millis(event.duration_us),
            millis(event.cpu_us),
            number(event.logical_reads),
            number(event.physical_reads),
            number(event.writes),
            number(event.row_count),
            number(event.session_id),
            optional(&event.database),
            optional(&event.application),
            optional(&event.login),
            optional(&event.host),
            optional(&event.object_name),
            number(event.error_number),
            text(&event.text),
        ];
        out.push_str(&row.join(","));
        out.push_str("\r\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_capture_survives_the_file() {
        let event = ProfilerEvent {
            id: 4,
            text: "SELECT N'é'".into(),
            duration_us: Some(1_234),
            fields: vec![("result".into(), "OK".into())],
            ..Default::default()
        };
        let file = CaptureFile::new(
            "Shop".into(),
            Some(ProfilerTemplate::Queries),
            ServerFilter::default(),
            2,
            vec![event],
        )
        .with_counts(CaptureCounts {
            missed: 2,
            let_go: 40_000,
            unreadable: 1,
            ..Default::default()
        });
        assert_eq!(CaptureFile::from_json(&file.to_json()), Ok(file));
    }

    #[test]
    fn other_files_are_refused() {
        assert_eq!(
            CaptureFile::from_json("{}"),
            Err(CaptureFileError::NotACapture)
        );
        assert_eq!(
            CaptureFile::from_json(r#"{"format":"sqlly-profiler-capture","version":9}"#),
            Err(CaptureFileError::Newer)
        );
    }

    #[test]
    fn csv_quotes_text_and_defuses_formulas() {
        let event = ProfilerEvent {
            timestamp: "t".into(),
            name: "e".into(),
            text: "SELECT \"a\",\n1".into(),
            application: Some("=cmd()".into()),
            duration_us: Some(1_500),
            ..Default::default()
        };
        let csv = events_to_csv([&event]);
        let row = csv.split_once("\r\n").unwrap().1;
        assert_eq!(
            row,
            "t,e,1.500,,,,,,,,\"'=cmd()\",,,,,\"SELECT \"\"a\"\",\n1\"\r\n"
        );
    }
}
