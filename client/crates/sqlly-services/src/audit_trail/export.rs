//! Look through the log, and copy it out as CSV or JSON Lines.

use std::io::Write;

use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};

use super::store::{SealedEntry, Trail, for_each_line};
use super::{AuditAction, AuditError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// The lines exactly as stored, hashes included.
    JsonLines,
    Csv,
}

impl Format {
    pub fn extension(self) -> &'static str {
        match self {
            Self::JsonLines => "jsonl",
            Self::Csv => "csv",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Filter {
    pub action: Option<AuditAction>,
    /// From this moment on.
    pub since: Option<DateTime<Utc>>,
    /// Before this moment.
    pub until: Option<DateTime<Utc>>,
    /// Text in any field, without case.
    pub text: String,
}

impl Filter {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    pub fn matches(&self, sealed: &SealedEntry) -> bool {
        let e = &sealed.entry;
        if self.action.is_some_and(|action| action != e.action)
            || self.since.is_some_and(|since| e.at < since)
            || self.until.is_some_and(|until| e.at >= until)
        {
            return false;
        }
        let wanted = self.text.trim().to_lowercase();
        wanted.is_empty()
            || [
                Some(e.actor.as_str()),
                e.connection_name.as_deref(),
                e.database.as_deref(),
                e.sql_sha256.as_deref(),
                e.sql_redacted.as_deref(),
                e.subject.as_deref(),
                e.reason.as_deref(),
            ]
            .into_iter()
            .flatten()
            .any(|field| field.to_lowercase().contains(&wanted))
    }
}

/// A moment as people write it: `2026-12-24T09:30:00Z`, or a date for that
/// day's start (its end with `end_of_day`), both in UTC.
pub fn parse_moment(text: &str, end_of_day: bool) -> Result<DateTime<Utc>, String> {
    let text = text.trim();
    let bad =
        || format!("{text:?} is not a date (2026-12-24) or a UTC time (2026-12-24T09:30:00Z)");
    if let Ok(day) = NaiveDate::parse_from_str(text, "%Y-%m-%d") {
        let day = if end_of_day {
            day.succ_opt().ok_or_else(bad)?
        } else {
            day
        };
        return Ok(day.and_time(chrono::NaiveTime::MIN).and_utc());
    }
    DateTime::parse_from_rfc3339(text)
        .map(|at| at.with_timezone(&Utc))
        .map_err(|_| bad())
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Page {
    /// Newest first.
    pub entries: Vec<SealedEntry>,
    /// Older matches exist and were left out.
    pub more: bool,
    /// Lines that could not be read. Verification says what is wrong.
    pub unreadable: u64,
}

/// The newest `limit` entries that match.
pub fn newest(trail: &Trail, filter: &Filter, limit: usize) -> Result<Page, AuditError> {
    let mut page = Page::default();
    for (_, path, len) in trail.snapshot()?.files.into_iter().rev() {
        let room = limit + 1 - page.entries.len();
        let mut found = std::collections::VecDeque::new();
        for_each_line(&path, len, |line| {
            match serde_json::from_slice::<SealedEntry>(line) {
                Ok(entry) if filter.matches(&entry) => {
                    if found.len() == room {
                        found.pop_front();
                    }
                    found.push_back(entry);
                }
                Ok(_) => {}
                Err(_) => page.unreadable += 1,
            }
            Ok(())
        })
        .map_err(|e| AuditError::io(&path, &e))?;
        page.entries.extend(found.into_iter().rev());
        if page.entries.len() > limit {
            page.entries.truncate(limit);
            page.more = true;
            break;
        }
    }
    Ok(page)
}

/// What an export wrote.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Exported {
    pub entries: u64,
    /// Lines left out because they could not be read.
    pub unreadable: u64,
}

const CSV_HEADER: &str = "seq,at,action,actor,connection_id,connection,database,subject,reason,rows,sql,sql_sha256,prev,hash\n";

/// Copy every matching entry to `out`, oldest first. A line that cannot be
/// read is copied as it is to JSON Lines when there is no filter, so a full
/// copy shows the same damage as the original.
pub fn export(
    trail: &Trail,
    filter: &Filter,
    format: Format,
    out: &mut dyn Write,
) -> Result<Exported, AuditError> {
    let snapshot = trail.snapshot()?;
    let mut done = Exported::default();
    if format == Format::Csv {
        out.write_all(CSV_HEADER.as_bytes())
            .map_err(|e| AuditError::io(trail.dir(), &e))?;
    }
    for (_, path, len) in snapshot.files {
        for_each_line(&path, len, |line| {
            let entry = serde_json::from_slice::<SealedEntry>(line).ok();
            let wanted = match &entry {
                Some(entry) => filter.matches(entry),
                None => {
                    done.unreadable += 1;
                    format == Format::JsonLines && filter.is_empty()
                }
            };
            if !wanted {
                return Ok(());
            }
            match (format, &entry) {
                (Format::JsonLines, _) => {
                    out.write_all(line)?;
                    out.write_all(b"\n")?;
                }
                (Format::Csv, Some(entry)) => out.write_all(csv_row(entry).as_bytes())?,
                (Format::Csv, None) => return Ok(()),
            }
            done.entries += u64::from(entry.is_some());
            Ok(())
        })
        .map_err(|e| AuditError::io(&path, &e))?;
    }
    out.flush().map_err(|e| AuditError::io(trail.dir(), &e))?;
    Ok(done)
}

fn csv_row(sealed: &SealedEntry) -> String {
    let e = &sealed.entry;
    let text = |field: &Option<String>| field.clone().unwrap_or_default();
    [
        sealed.seq.to_string(),
        e.at.to_rfc3339_opts(SecondsFormat::Millis, true),
        e.action.id().to_string(),
        e.actor.clone(),
        e.connection_id.map(|id| id.to_string()).unwrap_or_default(),
        text(&e.connection_name),
        text(&e.database),
        text(&e.subject),
        text(&e.reason),
        e.rows.map(|n| n.to_string()).unwrap_or_default(),
        text(&e.sql_redacted),
        text(&e.sql_sha256),
        sealed.prev.clone(),
        sealed.hash.clone(),
    ]
    .iter()
    .map(|field| csv_field(field))
    .collect::<Vec<_>>()
    .join(",")
        + "\n"
}

/// Quoted where CSV needs it. Text a spreadsheet would run as a formula gets
/// a leading apostrophe: reasons and names are typed by people.
fn csv_field(field: &str) -> String {
    let formula = field.starts_with(['=', '+', '-', '@', '\t', '\r']);
    let guarded = if formula {
        format!("'{field}")
    } else {
        field.to_string()
    };
    if guarded.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", guarded.replace('"', "\"\""))
    } else {
        guarded
    }
}
