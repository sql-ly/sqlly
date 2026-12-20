//! Item job schedules ("what is scheduled to run next").
//!
//! Read with List Item Schedules,
//! `GET /v1/workspaces/{workspaceId}/items/{itemId}/jobs/{jobType}/schedules`
//! (<https://learn.microsoft.com/en-us/rest/api/fabric/core/job-scheduler/list-item-schedules>).
//! Fabric reports each schedule's configuration but not when it next runs,
//! so the next occurrences here are computed by SQLLY from the schedule and
//! must always be labelled that way.
//!
//! Semantic model refresh schedules live in the Power BI REST API, not in
//! the Fabric job scheduler, and are not read here.

use chrono::{
    DateTime, Datelike, Duration, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc, Weekday,
};

use crate::model::{ItemType, ResourceKey};
use crate::rest::{
    ApiError, FabricClient, FabricTransport, Listing, Page, Sleeper, encode_path_segment, json_str,
    non_empty, parse_page, parse_utc,
};

/// How often a schedule fires, as Fabric configures it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScheduleConfig {
    /// `Cron`: every `interval` minutes from the start time.
    Interval { minutes: u32 },
    /// `Daily`: at each of `times` every day.
    Daily { times: Vec<NaiveTime> },
    /// `Weekly`: at each of `times` on each of `weekdays`.
    Weekly {
        weekdays: Vec<Weekday>,
        times: Vec<NaiveTime>,
    },
    /// `Monthly`: every `recurrence` months on `occurrence`, at `times`.
    Monthly {
        recurrence: u32,
        occurrence: MonthlyOccurrence,
        times: Vec<NaiveTime>,
    },
    /// A type SQLLY does not know, or a known type missing its fields; the
    /// raw `type` is kept so it is listed, never dropped.
    Other { raw_type: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MonthlyOccurrence {
    /// Day `1..=31`; months without that day are skipped.
    DayOfMonth(u32),
    /// The `week`-th (1 = First … 5 = Fifth) `weekday` of the month.
    OrdinalWeekday { week: u32, weekday: Weekday },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ItemSchedule {
    pub id: String,
    pub item: ResourceKey,
    /// The job type the schedule runs (`Pipeline`, `RunNotebook`, …).
    pub job_type: String,
    pub enabled: bool,
    pub created: Option<DateTime<Utc>>,
    pub config: ScheduleConfig,
    /// Start and end of the window, in `time_zone` (Fabric sends local
    /// wall-clock times; a `Z` suffix does not make them UTC).
    pub start: Option<NaiveDateTime>,
    pub end: Option<NaiveDateTime>,
    /// Windows time zone ID, as Fabric sends it (`Central Standard Time`).
    pub time_zone: Option<String>,
}

/// Job types whose schedules SQLLY reads for an item type. Taken from
/// Microsoft Learn: `Pipeline` (pipeline REST API), `RunNotebook` (notebook
/// public API), `TableMaintenance` (lakehouse API), `Execute` (Dataflow
/// background jobs) and `sparkjob` (Spark job definition runs). Other
/// types have no documented schedulable job type.
pub fn schedule_job_types(item_type: &ItemType) -> &'static [&'static str] {
    match item_type {
        ItemType::DataPipeline => &["Pipeline"],
        ItemType::Notebook => &["RunNotebook"],
        ItemType::SparkJobDefinition => &["sparkjob"],
        ItemType::Lakehouse => &["TableMaintenance"],
        ItemType::Dataflow => &["Execute"],
        ItemType::CopyJob => &["CopyJob"],
        _ => &[],
    }
}

/// Fabric date-times without a zone (`2024-04-28T00:00:00`), with
/// fractional seconds, or with a `Z` that does not change their meaning.
fn parse_local(v: &serde_json::Value, key: &str) -> Option<NaiveDateTime> {
    let raw = v.get(key)?.as_str()?.trim().trim_end_matches(['Z', 'z']);
    NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%.f")
        .or_else(|_| NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M"))
        .ok()
}

fn parse_times(v: &serde_json::Value) -> Option<Vec<NaiveTime>> {
    let list = v.get("times")?.as_array()?;
    let mut times: Vec<NaiveTime> = list
        .iter()
        .filter_map(|t| {
            let s = t.as_str()?.trim();
            NaiveTime::parse_from_str(s, "%H:%M")
                .or_else(|_| NaiveTime::parse_from_str(s, "%H:%M:%S"))
                .ok()
        })
        .collect();
    if times.is_empty() || times.len() != list.len() {
        return None;
    }
    times.sort();
    times.dedup();
    Some(times)
}

fn parse_weekday(raw: &str) -> Option<Weekday> {
    raw.trim().parse().ok()
}

fn parse_config(c: &serde_json::Value) -> ScheduleConfig {
    let raw_type = json_str(c, "type").unwrap_or_default();
    let other = || ScheduleConfig::Other {
        raw_type: raw_type.clone(),
    };
    match raw_type.as_str() {
        "Cron" => match c.get("interval").and_then(|i| i.as_u64()) {
            Some(m) if m >= 1 && m <= u64::from(u32::MAX) => {
                ScheduleConfig::Interval { minutes: m as u32 }
            }
            _ => other(),
        },
        "Daily" => match parse_times(c) {
            Some(times) => ScheduleConfig::Daily { times },
            None => other(),
        },
        "Weekly" => {
            let days: Option<Vec<Weekday>> =
                c.get("weekdays").and_then(|w| w.as_array()).map(|w| {
                    w.iter()
                        .filter_map(|d| parse_weekday(d.as_str()?))
                        .collect()
                });
            let raw_len = c
                .get("weekdays")
                .and_then(|w| w.as_array())
                .map_or(0, Vec::len);
            match (days, parse_times(c)) {
                (Some(mut weekdays), Some(times))
                    if !weekdays.is_empty() && weekdays.len() == raw_len =>
                {
                    weekdays.sort_by_key(|d| d.num_days_from_monday());
                    weekdays.dedup();
                    ScheduleConfig::Weekly { weekdays, times }
                }
                _ => other(),
            }
        }
        "Monthly" => {
            let recurrence = c
                .get("recurrence")
                .and_then(|r| r.as_u64())
                .filter(|r| (1..=12).contains(r));
            let occurrence =
                c.get("occurrence")
                    .and_then(|o| match json_str(o, "occurrenceType")?.as_str() {
                        "DayOfMonth" => o
                            .get("dayOfMonth")?
                            .as_u64()
                            .filter(|d| (1..=31).contains(d))
                            .map(|d| MonthlyOccurrence::DayOfMonth(d as u32)),
                        "OrdinalWeekday" => {
                            let week = match json_str(o, "weekIndex")?.as_str() {
                                "First" => 1,
                                "Second" => 2,
                                "Third" => 3,
                                "Fourth" => 4,
                                "Fifth" => 5,
                                _ => return None,
                            };
                            let weekday = parse_weekday(&json_str(o, "weekday")?)?;
                            Some(MonthlyOccurrence::OrdinalWeekday { week, weekday })
                        }
                        _ => None,
                    });
            match (recurrence, occurrence, parse_times(c)) {
                (Some(r), Some(occurrence), Some(times)) => ScheduleConfig::Monthly {
                    recurrence: r as u32,
                    occurrence,
                    times,
                },
                _ => other(),
            }
        }
        _ => other(),
    }
}

/// `List Item Schedules` body: `{value:[{id,enabled,createdDateTime,
/// configuration:{type,startDateTime,endDateTime,localTimeZoneId,…},owner}],
/// continuationToken,continuationUri}`.
pub fn parse_schedules_page(
    body: &str,
    item: &ResourceKey,
    job_type: &str,
) -> Result<Page<ItemSchedule>, ApiError> {
    parse_page(body, |v| {
        let id = non_empty(json_str(v, "id"))
            .ok_or_else(|| ApiError::InvalidResponse("schedule is missing `id`".into()))?;
        let config = v.get("configuration").cloned().unwrap_or_default();
        Ok(ItemSchedule {
            id,
            item: item.clone(),
            job_type: job_type.to_string(),
            enabled: v.get("enabled").and_then(|e| e.as_bool()).unwrap_or(false),
            created: parse_utc(v, "createdDateTime"),
            start: parse_local(&config, "startDateTime"),
            end: parse_local(&config, "endDateTime"),
            time_zone: non_empty(json_str(&config, "localTimeZoneId")),
            config: parse_config(&config),
        })
    })
}

impl<T: FabricTransport + ?Sized, S: Sleeper + ?Sized> FabricClient<'_, T, S> {
    /// Every schedule of one job type on an item, following continuation.
    pub async fn list_item_schedules(
        &self,
        key: &ResourceKey,
        job_type: &str,
    ) -> Result<Listing<ItemSchedule>, ApiError> {
        let url = format!(
            "{}/jobs/{}/schedules",
            self.item_url(key),
            encode_path_segment(job_type)
        );
        self.list_paged(url, |body| parse_schedules_page(body, key, job_type))
            .await
    }
}

/// Windows time zone IDs Fabric uses, mapped to IANA zones (CLDR
/// `windowsZones`, territory 001). IANA names are accepted as well.
pub fn time_zone(id: &str) -> Option<chrono_tz::Tz> {
    let iana = match id.trim() {
        "UTC" | "Coordinated Universal Time" | "GMT Standard Time (UTC)" => "Etc/UTC",
        "Dateline Standard Time" => "Etc/GMT+12",
        "UTC-11" => "Etc/GMT+11",
        "Hawaiian Standard Time" => "Pacific/Honolulu",
        "Alaskan Standard Time" => "America/Anchorage",
        "Pacific Standard Time (Mexico)" => "America/Tijuana",
        "Pacific Standard Time" => "America/Los_Angeles",
        "US Mountain Standard Time" => "America/Phoenix",
        "Mountain Standard Time (Mexico)" => "America/Mazatlan",
        "Mountain Standard Time" => "America/Denver",
        "Central America Standard Time" => "America/Guatemala",
        "Central Standard Time" => "America/Chicago",
        "Central Standard Time (Mexico)" => "America/Mexico_City",
        "Canada Central Standard Time" => "America/Regina",
        "SA Pacific Standard Time" => "America/Bogota",
        "Eastern Standard Time (Mexico)" => "America/Cancun",
        "Eastern Standard Time" => "America/New_York",
        "US Eastern Standard Time" => "America/Indianapolis",
        "Venezuela Standard Time" => "America/Caracas",
        "Atlantic Standard Time" => "America/Halifax",
        "SA Western Standard Time" => "America/La_Paz",
        "Pacific SA Standard Time" => "America/Santiago",
        "Newfoundland Standard Time" => "America/St_Johns",
        "E. South America Standard Time" => "America/Sao_Paulo",
        "Argentina Standard Time" => "America/Buenos_Aires",
        "SA Eastern Standard Time" => "America/Cayenne",
        "Greenland Standard Time" => "America/Godthab",
        "Montevideo Standard Time" => "America/Montevideo",
        "UTC-02" => "Etc/GMT+2",
        "Azores Standard Time" => "Atlantic/Azores",
        "Cape Verde Standard Time" => "Atlantic/Cape_Verde",
        "GMT Standard Time" => "Europe/London",
        "Greenwich Standard Time" => "Atlantic/Reykjavik",
        "Morocco Standard Time" => "Africa/Casablanca",
        "W. Europe Standard Time" => "Europe/Berlin",
        "Central Europe Standard Time" => "Europe/Budapest",
        "Romance Standard Time" => "Europe/Paris",
        "Central European Standard Time" => "Europe/Warsaw",
        "W. Central Africa Standard Time" => "Africa/Lagos",
        "GTB Standard Time" => "Europe/Bucharest",
        "Middle East Standard Time" => "Asia/Beirut",
        "Egypt Standard Time" => "Africa/Cairo",
        "E. Europe Standard Time" => "Europe/Chisinau",
        "South Africa Standard Time" => "Africa/Johannesburg",
        "FLE Standard Time" => "Europe/Kiev",
        "Israel Standard Time" => "Asia/Jerusalem",
        "Jordan Standard Time" => "Asia/Amman",
        "Arabic Standard Time" => "Asia/Baghdad",
        "Turkey Standard Time" => "Europe/Istanbul",
        "Arab Standard Time" => "Asia/Riyadh",
        "Russian Standard Time" => "Europe/Moscow",
        "E. Africa Standard Time" => "Africa/Nairobi",
        "Iran Standard Time" => "Asia/Tehran",
        "Arabian Standard Time" => "Asia/Dubai",
        "Azerbaijan Standard Time" => "Asia/Baku",
        "Georgian Standard Time" => "Asia/Tbilisi",
        "Afghanistan Standard Time" => "Asia/Kabul",
        "West Asia Standard Time" => "Asia/Tashkent",
        "Pakistan Standard Time" => "Asia/Karachi",
        "India Standard Time" => "Asia/Calcutta",
        "Sri Lanka Standard Time" => "Asia/Colombo",
        "Nepal Standard Time" => "Asia/Katmandu",
        "Central Asia Standard Time" => "Asia/Almaty",
        "Bangladesh Standard Time" => "Asia/Dhaka",
        "Myanmar Standard Time" => "Asia/Rangoon",
        "SE Asia Standard Time" => "Asia/Bangkok",
        "China Standard Time" => "Asia/Shanghai",
        "Singapore Standard Time" => "Asia/Singapore",
        "Taipei Standard Time" => "Asia/Taipei",
        "W. Australia Standard Time" => "Australia/Perth",
        "Korea Standard Time" => "Asia/Seoul",
        "Tokyo Standard Time" => "Asia/Tokyo",
        "Cen. Australia Standard Time" => "Australia/Adelaide",
        "AUS Central Standard Time" => "Australia/Darwin",
        "E. Australia Standard Time" => "Australia/Brisbane",
        "AUS Eastern Standard Time" => "Australia/Sydney",
        "Tasmania Standard Time" => "Australia/Hobart",
        "West Pacific Standard Time" => "Pacific/Port_Moresby",
        "Central Pacific Standard Time" => "Pacific/Guadalcanal",
        "New Zealand Standard Time" => "Pacific/Auckland",
        "UTC+12" => "Etc/GMT-12",
        "Fiji Standard Time" => "Pacific/Fiji",
        "Tonga Standard Time" => "Pacific/Tongatapu",
        other => other,
    };
    iana.parse().ok()
}

/// When a schedule next runs, as far as SQLLY can tell from its
/// configuration. Fabric does not report this.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NextRuns {
    /// Computed occurrences, soonest first (never empty).
    At(Vec<DateTime<Utc>>),
    /// The schedule is turned off, so it does not run.
    Disabled,
    /// No occurrence is left before the schedule's end.
    Ended,
    /// The time zone is not one SQLLY knows, so wall-clock times cannot be
    /// placed; the raw ID is kept.
    UnknownTimeZone(String),
    /// The configuration type is not one SQLLY can compute.
    NotComputed,
}

/// Up to `count` occurrences after `now`, inside the schedule's window.
/// Wall-clock times are placed in the schedule's own time zone (UTC when it
/// names none); an hour skipped by a daylight-saving change runs an hour
/// later, and a repeated hour runs at its first occurrence.
pub fn next_runs(s: &ItemSchedule, now: DateTime<Utc>, count: usize) -> NextRuns {
    if !s.enabled {
        return NextRuns::Disabled;
    }
    if matches!(s.config, ScheduleConfig::Other { .. }) {
        return NextRuns::NotComputed;
    }
    let tz = match s.time_zone.as_deref() {
        None => chrono_tz::Tz::UTC,
        Some(id) => match time_zone(id) {
            Some(tz) => tz,
            None => return NextRuns::UnknownTimeZone(id.to_string()),
        },
    };
    let place = |local: NaiveDateTime| -> Option<DateTime<Utc>> {
        tz.from_local_datetime(&local)
            .earliest()
            .or_else(|| {
                tz.from_local_datetime(&(local + Duration::hours(1)))
                    .earliest()
            })
            .map(|t| t.with_timezone(&Utc))
    };
    let start = s.start.and_then(place);
    let end = s.end.and_then(place);
    if end.is_some_and(|e| e <= now) {
        return NextRuns::Ended;
    }
    let in_window = |t: DateTime<Utc>| t > now && start.is_none_or(|st| t >= st);
    let past_end = |t: DateTime<Utc>| end.is_some_and(|e| t > e);
    let mut out = Vec::new();
    match &s.config {
        ScheduleConfig::Interval { minutes } => {
            let step = Duration::minutes(i64::from(*minutes));
            let Some(anchor) = start else {
                return NextRuns::NotComputed;
            };
            let mut t = if anchor > now {
                anchor
            } else {
                let step_secs = step.num_seconds();
                let steps = (now - anchor).num_seconds() / step_secs + 1;
                let Some(offset_secs) = steps.checked_mul(step_secs) else {
                    return NextRuns::NotComputed;
                };
                let Some(next) = anchor.checked_add_signed(Duration::seconds(offset_secs)) else {
                    return NextRuns::NotComputed;
                };
                next
            };
            while out.len() < count && !past_end(t) {
                out.push(t);
                let Some(next) = t.checked_add_signed(step) else {
                    break;
                };
                t = next;
            }
        }
        ScheduleConfig::Daily { times }
        | ScheduleConfig::Weekly { times, .. }
        | ScheduleConfig::Monthly { times, .. } => {
            let today = now.with_timezone(&tz).date_naive();
            let first = s.start.map_or(today, |st| st.date().max(today));
            // Long enough for a monthly schedule every 12 months on a fifth
            // weekday or Feb 29 to come round across leap-year gaps.
            let mut day = first - Duration::days(1);
            for _ in 0..(366 * 8) {
                if out.len() >= count {
                    break;
                }
                if end.is_some_and(|e| place(day.and_time(NaiveTime::MIN)).is_some_and(|d| d > e)) {
                    break;
                }
                if day_matches(&s.config, day, s.start.map(|st| st.date())) {
                    for time in times {
                        let Some(t) = place(day.and_time(*time)) else {
                            continue;
                        };
                        if past_end(t) || out.len() >= count {
                            break;
                        }
                        if in_window(t) {
                            out.push(t);
                        }
                    }
                }
                day += Duration::days(1);
            }
        }
        ScheduleConfig::Other { .. } => unreachable!("handled above"),
    }
    if out.is_empty() {
        if end.is_some() {
            NextRuns::Ended
        } else {
            NextRuns::NotComputed
        }
    } else {
        NextRuns::At(out)
    }
}

fn day_matches(config: &ScheduleConfig, day: NaiveDate, start: Option<NaiveDate>) -> bool {
    match config {
        ScheduleConfig::Daily { .. } => true,
        ScheduleConfig::Weekly { weekdays, .. } => weekdays.contains(&day.weekday()),
        ScheduleConfig::Monthly {
            recurrence,
            occurrence,
            ..
        } => {
            let month_no = |d: NaiveDate| d.year() * 12 + d.month0() as i32;
            let every = start.is_none_or(|st| {
                let gap = month_no(day) - month_no(st);
                gap >= 0 && gap % *recurrence as i32 == 0
            });
            every
                && match occurrence {
                    MonthlyOccurrence::DayOfMonth(d) => day.day() == *d,
                    MonthlyOccurrence::OrdinalWeekday { week, weekday } => {
                        day.weekday() == *weekday && (day.day() - 1) / 7 + 1 == *week
                    }
                }
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn key() -> ResourceKey {
        ResourceKey {
            workspace_id: "ws".into(),
            item_id: "item".into(),
        }
    }

    fn local(y: i32, m: u32, d: u32, h: u32, min: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(y, m, d)
            .unwrap()
            .and_hms_opt(h, min, 0)
            .unwrap()
    }

    fn utc(y: i32, m: u32, d: u32, h: u32, min: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, h, min, 0).unwrap()
    }

    fn hm(h: u32, m: u32) -> NaiveTime {
        NaiveTime::from_hms_opt(h, m, 0).unwrap()
    }

    fn schedule(config: ScheduleConfig, tz: Option<&str>) -> ItemSchedule {
        ItemSchedule {
            id: "s".into(),
            item: key(),
            job_type: "Pipeline".into(),
            enabled: true,
            created: None,
            config,
            start: Some(local(2026, 1, 1, 0, 0)),
            end: Some(local(2027, 12, 31, 23, 59)),
            time_zone: tz.map(str::to_string),
        }
    }

    #[test]
    fn parses_the_learn_examples_and_keeps_unknown_types() {
        let body = r#"{"value":[
          {"id":"5b218778-e7a5-4d73-8187-f10824047715","enabled":true,"createdDateTime":"2024-04-28T05:35:20.5366667",
           "configuration":{"startDateTime":"2024-04-28T00:00:00","endDateTime":"2024-04-30T23:59:00","localTimeZoneId":"Central Standard Time","type":"Cron","interval":10},
           "owner":{"id":"8eedb1b0-3af8-4b17-8e7e-663e61e12211","type":"User"}},
          {"id":"d2","enabled":false,"configuration":{"startDateTime":"2024-04-28T00:00:00Z","endDateTime":"2024-04-30T23:59:00Z","localTimeZoneId":"Central Standard Time","type":"Weekly","weekdays":["Monday","Tuesday"],"times":["17:00","08:00"]}},
          {"id":"d3","enabled":true,"configuration":{"type":"Daily","times":["10:00"],"startDateTime":"2024-04-28T00:00:00","endDateTime":"2024-04-30T23:59:00","localTimeZoneId":"UTC"}},
          {"id":"d4","enabled":true,"configuration":{"type":"Monthly","recurrence":2,"occurrence":{"occurrenceType":"OrdinalWeekday","weekIndex":"Second","weekday":"Tuesday"},"times":["02:30"]}},
          {"id":"d5","enabled":true,"configuration":{"type":"Hourly","everyHours":2}},
          {"id":"d6","enabled":true,"configuration":{"type":"Daily","times":["25:00"]}}
        ]}"#;
        let page = parse_schedules_page(body, &key(), "Pipeline").unwrap();
        let s = &page.items;
        assert_eq!(s.len(), 6);
        assert_eq!(s[0].config, ScheduleConfig::Interval { minutes: 10 });
        assert_eq!(s[0].time_zone.as_deref(), Some("Central Standard Time"));
        assert_eq!(s[0].start, Some(local(2024, 4, 28, 0, 0)));
        assert!(s[0].created.is_some());
        assert!(!s[1].enabled);
        assert_eq!(
            s[1].config,
            ScheduleConfig::Weekly {
                weekdays: vec![Weekday::Mon, Weekday::Tue],
                times: vec![hm(8, 0), hm(17, 0)],
            }
        );
        assert_eq!(
            s[1].end,
            Some(local(2024, 4, 30, 23, 59)),
            "Z does not mean UTC"
        );
        assert_eq!(
            s[3].config,
            ScheduleConfig::Monthly {
                recurrence: 2,
                occurrence: MonthlyOccurrence::OrdinalWeekday {
                    week: 2,
                    weekday: Weekday::Tue
                },
                times: vec![hm(2, 30)],
            }
        );
        assert_eq!(
            s[4].config,
            ScheduleConfig::Other {
                raw_type: "Hourly".into()
            }
        );
        assert_eq!(
            s[5].config,
            ScheduleConfig::Other {
                raw_type: "Daily".into()
            },
            "a known type with unreadable fields is kept with its raw type"
        );
        assert!(page.continuation_token.is_none());
    }

    #[test]
    fn interval_runs_count_from_the_start_time() {
        let s = schedule(ScheduleConfig::Interval { minutes: 15 }, Some("UTC"));
        let now = utc(2026, 12, 10, 9, 7);
        assert_eq!(
            next_runs(&s, now, 3),
            NextRuns::At(vec![
                utc(2026, 12, 10, 9, 15),
                utc(2026, 12, 10, 9, 30),
                utc(2026, 12, 10, 9, 45)
            ])
        );
        // Exactly on an occurrence: the next one, not now.
        let on = next_runs(&s, utc(2026, 12, 10, 9, 15), 1);
        assert_eq!(on, NextRuns::At(vec![utc(2026, 12, 10, 9, 30)]));
    }

    #[test]
    fn daily_times_are_placed_in_the_schedule_time_zone() {
        // 06:00 in Tokyo is 21:00 UTC the day before.
        let s = schedule(
            ScheduleConfig::Daily {
                times: vec![hm(6, 0), hm(18, 0)],
            },
            Some("Tokyo Standard Time"),
        );
        let now = utc(2026, 12, 10, 12, 0);
        assert_eq!(
            next_runs(&s, now, 3),
            NextRuns::At(vec![
                utc(2026, 12, 10, 21, 0),
                utc(2026, 12, 11, 9, 0),
                utc(2026, 12, 11, 21, 0)
            ])
        );
    }

    #[test]
    fn weekly_runs_follow_daylight_saving_in_their_zone() {
        // Mondays 07:30 in New York: EDT (UTC-4) before 2026-11-01, EST after.
        let s = schedule(
            ScheduleConfig::Weekly {
                weekdays: vec![Weekday::Mon],
                times: vec![hm(7, 30)],
            },
            Some("Eastern Standard Time"),
        );
        let now = utc(2026, 10, 20, 0, 0);
        assert_eq!(
            next_runs(&s, now, 3),
            NextRuns::At(vec![
                utc(2026, 10, 26, 11, 30),
                utc(2026, 11, 2, 12, 30),
                utc(2026, 11, 9, 12, 30)
            ])
        );
    }

    #[test]
    fn monthly_runs_skip_months_without_the_day_and_honour_recurrence() {
        let mut s = schedule(
            ScheduleConfig::Monthly {
                recurrence: 1,
                occurrence: MonthlyOccurrence::DayOfMonth(31),
                times: vec![hm(2, 0)],
            },
            None,
        );
        let now = utc(2027, 1, 1, 0, 0);
        assert_eq!(
            next_runs(&s, now, 3),
            NextRuns::At(vec![
                utc(2027, 1, 31, 2, 0),
                utc(2027, 3, 31, 2, 0),
                utc(2027, 5, 31, 2, 0)
            ])
        );
        s.config = ScheduleConfig::Monthly {
            recurrence: 2,
            occurrence: MonthlyOccurrence::OrdinalWeekday {
                week: 2,
                weekday: Weekday::Tue,
            },
            times: vec![hm(2, 30)],
        };
        // From a January start: January, March, May… second Tuesdays.
        assert_eq!(
            next_runs(&s, now, 2),
            NextRuns::At(vec![utc(2027, 1, 12, 2, 30), utc(2027, 3, 9, 2, 30)])
        );
    }

    #[test]
    fn the_window_bounds_the_runs() {
        let mut s = schedule(
            ScheduleConfig::Daily {
                times: vec![hm(10, 0)],
            },
            Some("UTC"),
        );
        s.start = Some(local(2026, 12, 20, 0, 0));
        s.end = Some(local(2026, 12, 21, 12, 0));
        let now = utc(2026, 12, 10, 0, 0);
        assert_eq!(
            next_runs(&s, now, 5),
            NextRuns::At(vec![utc(2026, 12, 20, 10, 0), utc(2026, 12, 21, 10, 0)])
        );
        s.end = Some(local(2026, 12, 1, 0, 0));
        assert_eq!(next_runs(&s, now, 5), NextRuns::Ended);
    }

    #[test]
    fn disabled_unknown_zone_and_unknown_type_are_said_not_guessed() {
        let mut s = schedule(
            ScheduleConfig::Interval { minutes: 5 },
            Some("Mars Standard Time"),
        );
        let now = utc(2026, 12, 10, 0, 0);
        assert_eq!(
            next_runs(&s, now, 3),
            NextRuns::UnknownTimeZone("Mars Standard Time".into())
        );
        s.enabled = false;
        assert_eq!(next_runs(&s, now, 3), NextRuns::Disabled);
        s.enabled = true;
        s.config = ScheduleConfig::Other {
            raw_type: "Hourly".into(),
        };
        assert_eq!(next_runs(&s, now, 3), NextRuns::NotComputed);
    }

    #[test]
    fn windows_and_iana_zone_names_resolve() {
        assert_eq!(
            time_zone("Central Standard Time"),
            Some(chrono_tz::America::Chicago)
        );
        assert_eq!(
            time_zone("W. Europe Standard Time"),
            Some(chrono_tz::Europe::Berlin)
        );
        assert_eq!(time_zone("Europe/Paris"), Some(chrono_tz::Europe::Paris));
        assert_eq!(time_zone("UTC"), Some(chrono_tz::Etc::UTC));
        assert_eq!(time_zone("Nowhere Standard Time"), None);
    }

    #[test]
    fn schedulable_types_are_the_documented_ones() {
        assert_eq!(schedule_job_types(&ItemType::DataPipeline), ["Pipeline"]);
        assert_eq!(schedule_job_types(&ItemType::Notebook), ["RunNotebook"]);
        assert!(schedule_job_types(&ItemType::SemanticModel).is_empty());
        assert!(schedule_job_types(&ItemType::Warehouse).is_empty());
    }

    #[test]
    fn schedules_are_listed_on_the_item_and_job_type_url() {
        use crate::test_support::{FakeTransport, NoSleep, reply, run};
        let t = FakeTransport::always(reply(200, r#"{"value":[]}"#));
        let client = FabricClient::new(&t, &NoSleep, "tok");
        let listing = run(client.list_item_schedules(&key(), "RunNotebook")).unwrap();
        assert!(listing.complete);
        assert_eq!(
            t.urls(),
            [
                "https://api.fabric.microsoft.com/v1/workspaces/ws/items/item/jobs/RunNotebook/schedules"
            ]
        );
    }
}
