//! Job Run Explorer (FST-013) model: job instances, durations and a shared
//! time axis for the timeline strip.

use chrono::{DateTime, Duration, Utc};

use crate::model::ResourceKey;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum JobStatus {
    NotStarted,
    InProgress,
    Completed,
    Failed,
    Cancelled,
    Deduped,
    /// Any status string SQLLY does not know, kept verbatim.
    Unknown(String),
}

impl JobStatus {
    pub fn from_api(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "notstarted" => Self::NotStarted,
            "inprogress" => Self::InProgress,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            "deduped" => Self::Deduped,
            _ => Self::Unknown(raw.to_string()),
        }
    }

    pub fn api_name(&self) -> &str {
        match self {
            Self::NotStarted => "NotStarted",
            Self::InProgress => "InProgress",
            Self::Completed => "Completed",
            Self::Failed => "Failed",
            Self::Cancelled => "Cancelled",
            Self::Deduped => "Deduped",
            Self::Unknown(raw) => raw.as_str(),
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Cancelled | Self::Deduped
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobInstance {
    pub id: String,
    pub item: ResourceKey,
    pub job_type: String,
    pub invoke_type: String,
    pub status: JobStatus,
    pub failure_code: Option<String>,
    pub failure_message: Option<String>,
    pub root_activity_id: Option<String>,
    pub start: Option<DateTime<Utc>>,
    pub end: Option<DateTime<Utc>>,
}

/// One activity of a pipeline run, from `queryactivityruns`. `input` and
/// `output` are kept as returned: their shape depends on the activity type.
#[derive(Clone, Debug, PartialEq)]
pub struct ActivityRun {
    pub name: String,
    pub activity_type: String,
    pub status: String,
    pub input: serde_json::Value,
    pub output: serde_json::Value,
}

impl ActivityRun {
    pub fn succeeded(&self) -> bool {
        self.status.eq_ignore_ascii_case("succeeded")
    }
}

/// The newest successful run of each item, newest first.
pub fn latest_success_per_item(runs: &[JobInstance]) -> Vec<&JobInstance> {
    let mut best: std::collections::BTreeMap<&ResourceKey, &JobInstance> = Default::default();
    for run in runs.iter().filter(|r| r.status == JobStatus::Completed) {
        let newer = best
            .get(&run.item)
            .is_none_or(|b| run.end.or(run.start) > b.end.or(b.start));
        if newer {
            best.insert(&run.item, run);
        }
    }
    let mut out: Vec<_> = best.into_values().collect();
    out.sort_by_key(|r| std::cmp::Reverse(r.end.or(r.start)));
    out
}

impl JobInstance {
    /// `end - start` when both are known; `None` otherwise (never guessed).
    pub fn duration(&self) -> Option<Duration> {
        Some(self.end? - self.start?)
    }
}

/// `850 ms`, `12.4 s`, `3m 05s`, `1h 02m`; negative → `None`.
pub fn format_duration(d: Duration) -> Option<String> {
    let ms = d.num_milliseconds();
    if ms < 0 {
        return None;
    }
    if ms < 1000 {
        return Some(format!("{ms} ms"));
    }
    // Unit chosen after rounding so 59.96 s reads `1m 00s`, not `60.0 s`.
    let tenths = (ms + 50) / 100;
    if tenths < 600 {
        return Some(format!("{}.{} s", tenths / 10, tenths % 10));
    }
    let secs = (ms + 500) / 1000;
    if secs < 3600 {
        return Some(format!("{}m {:02}s", secs / 60, secs % 60));
    }
    let mins = secs / 60;
    Some(format!("{}h {:02}m", mins / 60, mins % 60))
}

/// What the duration column says for a run. Only an in-progress run shows
/// time counting up; a queued or unrecognised run never reads as running.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunDuration {
    /// A finished run's `end - start`.
    Took(String),
    /// In progress: elapsed from start to `now`, `None` when start is missing.
    Running(Option<String>),
    NotStarted,
    Unknown,
    /// Finished, but the service did not report both timestamps.
    NotReported,
}

pub fn run_duration(run: &JobInstance, now: DateTime<Utc>) -> RunDuration {
    match &run.status {
        JobStatus::NotStarted => RunDuration::NotStarted,
        JobStatus::Unknown(_) => RunDuration::Unknown,
        JobStatus::InProgress => {
            RunDuration::Running(run.start.and_then(|start| format_duration(now - start)))
        }
        _ => match run.duration().and_then(format_duration) {
            Some(d) => RunDuration::Took(d),
            None => RunDuration::NotReported,
        },
    }
}

/// Newest start first; runs with no start last, then by id.
pub fn sort_newest_first(jobs: &mut [JobInstance]) {
    jobs.sort_by(|a, b| match (a.start, b.start) {
        (Some(x), Some(y)) => y.cmp(&x).then_with(|| a.id.cmp(&b.id)),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.id.cmp(&b.id),
    });
}

/// How a run's bar is drawn, so status reads from shape as well as color.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarMark {
    /// Finished normally: a solid bar.
    Solid,
    /// Failed: a solid bar ending in a tall tick.
    FailedEnd,
    /// Still running: a solid bar reaching the "now" line.
    OpenEnded,
    /// Queued: a hollow marker at its start.
    Queued,
    /// Cancelled, deduplicated or unrecognised: an outlined, unfilled bar.
    Hollow,
}

impl BarMark {
    pub fn for_status(status: &JobStatus) -> Self {
        match status {
            JobStatus::Completed => Self::Solid,
            JobStatus::Failed => Self::FailedEnd,
            JobStatus::InProgress => Self::OpenEnded,
            JobStatus::NotStarted => Self::Queued,
            JobStatus::Cancelled | JobStatus::Deduped | JobStatus::Unknown(_) => Self::Hollow,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TimelineBar {
    /// Index into the input slice.
    pub index: usize,
    /// Row of the strip the bar sits in; always 0 with a single lane.
    pub lane: usize,
    /// 0.0..=1.0 positions on the shared axis.
    pub start: f32,
    pub end: f32,
    /// Still running (no end): drawn to `now`.
    pub open_ended: bool,
    pub mark: BarMark,
}

/// A stretch of the timeline axis. A quiet stretch (a long while with no
/// run) is drawn much shorter than its real length so the busy stretches,
/// usually the recent end, stay readable.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AxisSegment {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    /// 0.0..=1.0 positions of the segment's ends on the drawn axis.
    pub from: f32,
    pub to: f32,
    /// Shortened quiet stretch.
    pub compressed: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Timeline {
    pub window_start: DateTime<Utc>,
    pub window_end: DateTime<Utc>,
    /// One item per lane, in order of each item's first run in the input.
    /// Empty when every run belongs to one item (a single shared lane).
    pub lanes: Vec<ResourceKey>,
    /// Items past the lane budget; their runs share one extra lane after
    /// `lanes` ("+k more").
    pub more_items: usize,
    /// Runs without a start time are omitted, except queued runs, which sit
    /// at `now`.
    pub bars: Vec<TimelineBar>,
    /// The axis, start to end: real stretches and shortened quiet ones.
    pub segments: Vec<AxisSegment>,
    /// Where `now` falls when the window reaches it (a run is still going
    /// or queued).
    pub now_at: Option<f32>,
}

impl Timeline {
    pub fn lane_count(&self) -> usize {
        (self.lanes.len() + usize::from(self.more_items > 0)).max(1)
    }

    /// Drops the bars of runs `keep` rejects (by index into the input), so
    /// a filtered list draws only its own runs while the axis, lanes and
    /// "now" line stay where they were for every run.
    pub fn retain_runs(&mut self, keep: impl Fn(usize) -> bool) {
        self.bars.retain(|b| keep(b.index));
    }

    /// Whether any quiet stretch is drawn shortened.
    pub fn has_compressed(&self) -> bool {
        self.segments.iter().any(|s| s.compressed)
    }

    /// 0.0..=1.0 position of `t` on the drawn axis, clamped to the window.
    pub fn position(&self, t: DateTime<Utc>) -> f32 {
        position_in(&self.segments, t)
    }

    /// Labelled ticks on whole-step boundaries (15 min up to 2 days) inside
    /// the real stretches only. The step is picked from the real time shown,
    /// so shortening quiet stretches makes the ticks finer. Ticks within
    /// `edge_gap` of either end, or closer than `min_spacing` to the previous
    /// tick, are dropped so labels never collide.
    pub fn ticks(&self, max_ticks: usize, edge_gap: f32, min_spacing: f32) -> Vec<AxisTick> {
        let real: i64 = self
            .segments
            .iter()
            .filter(|s| !s.compressed)
            .map(|s| (s.end - s.start).num_seconds())
            .sum();
        if real <= 0 || max_ticks == 0 {
            return Vec::new();
        }
        let Some(step) = TICK_STEPS_MIN
            .iter()
            .map(|m| m * 60)
            .find(|step| real / step < max_ticks as i64)
        else {
            return Vec::new();
        };
        let mut out: Vec<AxisTick> = Vec::new();
        for seg in self.segments.iter().filter(|s| !s.compressed) {
            let mut ts = seg.start.timestamp().div_euclid(step) * step;
            if ts < seg.start.timestamp() {
                ts += step;
            }
            while ts <= seg.end.timestamp() {
                if let Some(time) = DateTime::<Utc>::from_timestamp(ts, 0) {
                    let at = self.position(time);
                    let clear = out.last().is_none_or(|l| at - l.at >= min_spacing);
                    if at >= edge_gap && at <= 1.0 - edge_gap && clear {
                        out.push(AxisTick { at, time });
                    }
                }
                ts += step;
            }
        }
        out
    }

    /// Bars that would overlap on screen, grouped: per lane, a bar joins the
    /// group before it when it starts within `min_gap` of where that group
    /// ends. Indices into `bars`, by lane then start; groups of one are
    /// included so every bar appears exactly once.
    pub fn clusters(&self, min_gap: f32) -> Vec<Vec<usize>> {
        let mut order: Vec<usize> = (0..self.bars.len()).collect();
        order.sort_by(|&a, &b| {
            let (x, y) = (&self.bars[a], &self.bars[b]);
            x.lane
                .cmp(&y.lane)
                .then(x.start.total_cmp(&y.start))
                .then(a.cmp(&b))
        });
        let mut out: Vec<Vec<usize>> = Vec::new();
        let mut reach = (usize::MAX, f32::NEG_INFINITY);
        for ix in order {
            let bar = &self.bars[ix];
            match out.last_mut() {
                Some(group) if reach.0 == bar.lane && bar.start <= reach.1 + min_gap => {
                    group.push(ix);
                    reach.1 = reach.1.max(bar.end);
                }
                _ => {
                    out.push(vec![ix]);
                    reach = (bar.lane, bar.end);
                }
            }
        }
        out
    }
}

/// Tick steps in minutes, finest first.
const TICK_STEPS_MIN: [i64; 9] = [15, 30, 60, 120, 180, 360, 720, 1440, 2880];

fn position_in(segments: &[AxisSegment], t: DateTime<Utc>) -> f32 {
    for seg in segments {
        if t <= seg.end {
            let len = (seg.end - seg.start).num_milliseconds();
            if len <= 0 {
                return seg.from;
            }
            let f = ((t - seg.start).num_milliseconds() as f64 / len as f64).clamp(0.0, 1.0);
            return seg.from + (seg.to - seg.from) * f as f32;
        }
    }
    1.0
}

/// The axis for `busy` stretches inside the window: a gap with no run that
/// is longer than both a sixteenth of the window and 30 minutes is drawn at
/// a sixty-fourth of the window instead.
fn axis_segments(
    window_start: DateTime<Utc>,
    window_end: DateTime<Utc>,
    mut busy: Vec<(DateTime<Utc>, DateTime<Utc>)>,
) -> Vec<AxisSegment> {
    let span_ms = (window_end - window_start).num_milliseconds();
    if span_ms <= 0 || busy.is_empty() {
        return vec![AxisSegment {
            start: window_start,
            end: window_end,
            from: 0.0,
            to: 1.0,
            compressed: false,
        }];
    }
    busy.sort();
    let threshold = Duration::milliseconds(span_ms / 16).max(Duration::minutes(30));
    let mut quiet: Vec<(DateTime<Utc>, DateTime<Utc>)> = Vec::new();
    let mut reach = busy[0].1;
    for (start, end) in busy.iter().skip(1) {
        if *start - reach > threshold {
            quiet.push((reach, *start));
        }
        reach = reach.max(*end);
    }
    let mut pieces: Vec<(DateTime<Utc>, DateTime<Utc>, bool)> = Vec::new();
    let mut cursor = window_start;
    for (a, b) in quiet {
        if a > cursor {
            pieces.push((cursor, a, false));
        }
        pieces.push((a, b, true));
        cursor = b;
    }
    if window_end > cursor || pieces.is_empty() {
        pieces.push((cursor, window_end, false));
    }
    let squeezed = span_ms as f64 / 64.0;
    let weight = |(a, b, compressed): &(DateTime<Utc>, DateTime<Utc>, bool)| {
        if *compressed {
            squeezed
        } else {
            (*b - *a).num_milliseconds() as f64
        }
    };
    let total: f64 = pieces.iter().map(weight).sum();
    let real: f64 = pieces.iter().filter(|p| !p.2).map(weight).sum();
    if real < squeezed {
        // Next to nothing but quiet time: shortening it would leave the
        // whole strip shaded, so the axis stays linear.
        return axis_segments(window_start, window_end, Vec::new());
    }
    let mut acc = 0.0;
    let last = pieces.len() - 1;
    pieces
        .iter()
        .enumerate()
        .map(|(ix, piece)| {
            let from = (acc / total) as f32;
            acc += weight(piece);
            AxisSegment {
                start: piece.0,
                end: piece.1,
                from,
                to: if ix == last {
                    1.0
                } else {
                    (acc / total) as f32
                },
                compressed: piece.2,
            }
        })
        .collect()
}

/// Axis spans the earliest start to the latest end (or `now` for open or
/// queued runs), with long quiet stretches shortened (see [`Timeline`]).
/// Zero-length bars get a minimum width of 0.004. A queued run without a
/// start sits at `now`. With runs of more than one item, the first
/// `max_item_lanes` items (in input order) get a lane each and any others
/// share one more lane. `None` when no run has a start time.
pub fn timeline(
    jobs: &[JobInstance],
    now: DateTime<Utc>,
    max_item_lanes: usize,
) -> Option<Timeline> {
    const MIN_WIDTH: f32 = 0.004;
    let started: Vec<(usize, DateTime<Utc>, DateTime<Utc>, bool)> = jobs
        .iter()
        .enumerate()
        .filter_map(|(i, j)| {
            let start = j.start?;
            let end = j.end.unwrap_or(now).max(start);
            Some((i, start, end, j.end.is_none()))
        })
        .collect();
    let window_start = started.iter().map(|s| s.1).min()?;
    let queued: Vec<usize> = jobs
        .iter()
        .enumerate()
        .filter(|(_, j)| j.start.is_none() && j.status == JobStatus::NotStarted)
        .map(|(i, _)| i)
        .collect();
    let mut window_end = started.iter().map(|s| s.2).max()?;
    if !queued.is_empty() {
        window_end = window_end.max(now);
    }
    let mut drawn: Vec<(usize, DateTime<Utc>, DateTime<Utc>, bool)> = started;
    drawn.extend(queued.iter().map(|&i| (i, now, now, false)));
    drawn.sort_by_key(|d| d.0);

    let mut items: Vec<&ResourceKey> = Vec::new();
    for (i, ..) in &drawn {
        if !items.contains(&&jobs[*i].item) {
            items.push(&jobs[*i].item);
        }
    }
    let (lanes, more_items): (Vec<ResourceKey>, usize) = if items.len() <= 1 {
        (Vec::new(), 0)
    } else {
        let kept = items.len().min(max_item_lanes);
        (
            items[..kept].iter().map(|k| (*k).clone()).collect(),
            items.len() - kept,
        )
    };
    let segments = axis_segments(
        window_start,
        window_end,
        drawn.iter().map(|d| (d.1, d.2)).collect(),
    );
    let now_at = (window_end >= now).then(|| position_in(&segments, now));
    let bars = drawn
        .into_iter()
        .map(|(index, s, e, open_ended)| {
            let mut start = position_in(&segments, s);
            let mut end = position_in(&segments, e);
            if end - start < MIN_WIDTH {
                end = start + MIN_WIDTH;
                if end > 1.0 {
                    end = 1.0;
                    start = 1.0 - MIN_WIDTH;
                }
            }
            let lane = if lanes.is_empty() {
                0
            } else {
                lanes
                    .iter()
                    .position(|k| k == &jobs[index].item)
                    .unwrap_or(lanes.len())
            };
            TimelineBar {
                index,
                lane,
                start,
                end,
                open_ended,
                mark: BarMark::for_status(&jobs[index].status),
            }
        })
        .collect();
    Some(Timeline {
        window_start,
        window_end,
        lanes,
        more_items,
        bars,
        segments,
        now_at,
    })
}

/// How a run's status dot is drawn in the list, so status reads from shape
/// as well as colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusShape {
    /// Succeeded: a small filled dot.
    Dot,
    /// Failed: a crossed circle.
    Cross,
    /// Running: a partial ring.
    Spinner,
    /// Queued: an empty ring.
    Ring,
    /// Cancelled, skipped or unrecognised: a short dash.
    Dash,
}

impl StatusShape {
    pub fn for_status(status: &JobStatus) -> Self {
        match status {
            JobStatus::Completed => Self::Dot,
            JobStatus::Failed => Self::Cross,
            JobStatus::InProgress => Self::Spinner,
            JobStatus::NotStarted => Self::Ring,
            JobStatus::Cancelled | JobStatus::Deduped | JobStatus::Unknown(_) => Self::Dash,
        }
    }
}

/// How a timeline bar is toned: succeeded runs stay neutral so colour
/// only marks what needs a look (failed) or is still moving.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarTone {
    Neutral,
    Failed,
    Active,
}

impl BarTone {
    pub fn for_status(status: &JobStatus) -> Self {
        match status {
            JobStatus::Failed => Self::Failed,
            JobStatus::InProgress | JobStatus::NotStarted => Self::Active,
            _ => Self::Neutral,
        }
    }
}

/// A labelled tick on the timeline axis.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AxisTick {
    /// 0.0..=1.0 position on the axis.
    pub at: f32,
    pub time: DateTime<Utc>,
}

/// Ticks on whole-step boundaries (15 min up to 1 day) between the window
/// ends, at most `max_ticks`, skipping any within `edge_gap` of either end
/// so they never collide with the start and end labels.
pub fn axis_ticks(
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    max_ticks: usize,
    edge_gap: f32,
) -> Vec<AxisTick> {
    let span = (end - start).num_seconds();
    if span <= 0 || max_ticks == 0 {
        return Vec::new();
    }
    const STEPS_MIN: [i64; 9] = [15, 30, 60, 120, 180, 360, 720, 1440, 2880];
    let Some(step) = STEPS_MIN
        .iter()
        .map(|m| m * 60)
        .find(|step| span / step < max_ticks as i64)
    else {
        return Vec::new();
    };
    let first = (start.timestamp() / step + 1) * step;
    let mut out = Vec::new();
    let mut ts = first;
    while ts < end.timestamp() {
        let at = (ts - start.timestamp()) as f32 / span as f32;
        if at >= edge_gap
            && at <= 1.0 - edge_gap
            && let Some(time) = DateTime::<Utc>::from_timestamp(ts, 0)
        {
            out.push(AxisTick { at, time });
        }
        ts += step;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn t(h: u32, m: u32, s: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 3, 1, h, m, s).unwrap()
    }

    fn job(id: &str, start: Option<DateTime<Utc>>, end: Option<DateTime<Utc>>) -> JobInstance {
        JobInstance {
            id: id.into(),
            item: ResourceKey {
                workspace_id: "ws".into(),
                item_id: "item".into(),
            },
            job_type: "Pipeline".into(),
            invoke_type: "Manual".into(),
            status: JobStatus::Completed,
            failure_code: None,
            failure_message: None,
            root_activity_id: None,
            start,
            end,
        }
    }

    #[test]
    fn latest_success_is_per_item_and_skips_failures() {
        let on = |item: &str, id: &str, end: u32, status: JobStatus| JobInstance {
            item: ResourceKey {
                workspace_id: "ws".into(),
                item_id: item.into(),
            },
            status,
            ..job(id, Some(t(end, 0, 0)), Some(t(end, 5, 0)))
        };
        let runs = [
            on("a", "a-old", 8, JobStatus::Completed),
            on("a", "a-new", 9, JobStatus::Completed),
            on("a", "a-failed", 10, JobStatus::Failed),
            on("b", "b-only", 11, JobStatus::Completed),
            on("c", "c-running", 12, JobStatus::InProgress),
        ];
        let ids: Vec<_> = latest_success_per_item(&runs)
            .into_iter()
            .map(|r| r.id.as_str())
            .collect();
        assert_eq!(ids, ["b-only", "a-new"]);
    }

    #[test]
    fn duration_text_follows_status() {
        let now = t(10, 12, 0);
        let with = |status: JobStatus, start, end| JobInstance {
            status,
            ..job("j", start, end)
        };
        assert_eq!(
            run_duration(&with(JobStatus::NotStarted, Some(t(10, 0, 0)), None), now),
            RunDuration::NotStarted
        );
        assert_eq!(
            run_duration(
                &with(JobStatus::Unknown("Paused".into()), Some(t(10, 0, 0)), None),
                now
            ),
            RunDuration::Unknown
        );
        assert_eq!(
            run_duration(&with(JobStatus::InProgress, Some(t(10, 0, 0)), None), now),
            RunDuration::Running(Some("12m 00s".into()))
        );
        assert_eq!(
            run_duration(&with(JobStatus::InProgress, None, None), now),
            RunDuration::Running(None)
        );
        assert_eq!(
            run_duration(
                &with(JobStatus::Failed, Some(t(10, 0, 0)), Some(t(10, 0, 30))),
                now
            ),
            RunDuration::Took("30.0 s".into())
        );
        assert_eq!(
            run_duration(&with(JobStatus::Completed, Some(t(10, 0, 0)), None), now),
            RunDuration::NotReported
        );
    }

    #[test]
    fn status_parses_known_values_case_insensitively() {
        assert_eq!(JobStatus::from_api("NotStarted"), JobStatus::NotStarted);
        assert_eq!(JobStatus::from_api("inprogress"), JobStatus::InProgress);
        assert_eq!(JobStatus::from_api("COMPLETED"), JobStatus::Completed);
        assert_eq!(JobStatus::from_api("Failed"), JobStatus::Failed);
        assert_eq!(JobStatus::from_api("Cancelled"), JobStatus::Cancelled);
        assert_eq!(JobStatus::from_api("deDuped"), JobStatus::Deduped);
        assert_eq!(
            JobStatus::from_api("Canceled"),
            JobStatus::Unknown("Canceled".into())
        );
        assert_eq!(JobStatus::from_api(""), JobStatus::Unknown(String::new()));
        assert!(JobStatus::Deduped.is_terminal());
        assert!(!JobStatus::InProgress.is_terminal());
        assert!(!JobStatus::Unknown("x".into()).is_terminal());
    }

    #[test]
    fn duration_needs_both_ends() {
        assert_eq!(
            job("a", Some(t(1, 0, 0)), Some(t(1, 0, 30))).duration(),
            Some(Duration::seconds(30))
        );
        assert_eq!(job("a", Some(t(1, 0, 0)), None).duration(), None);
        assert_eq!(job("a", None, Some(t(1, 0, 0))).duration(), None);
    }

    #[test]
    fn duration_formatting_boundaries() {
        let f = |ms: i64| format_duration(Duration::milliseconds(ms));
        assert_eq!(f(-1), None);
        assert_eq!(f(0).as_deref(), Some("0 ms"));
        assert_eq!(f(850).as_deref(), Some("850 ms"));
        assert_eq!(f(999).as_deref(), Some("999 ms"));
        assert_eq!(f(1000).as_deref(), Some("1.0 s"));
        assert_eq!(f(12_400).as_deref(), Some("12.4 s"));
        assert_eq!(f(59_940).as_deref(), Some("59.9 s"));
        assert_eq!(f(59_960).as_deref(), Some("1m 00s"));
        assert_eq!(f(60_000).as_deref(), Some("1m 00s"));
        assert_eq!(f(185_000).as_deref(), Some("3m 05s"));
        assert_eq!(f(3_599_000).as_deref(), Some("59m 59s"));
        assert_eq!(f(3_600_000).as_deref(), Some("1h 00m"));
        assert_eq!(f(3_720_000).as_deref(), Some("1h 02m"));
        assert_eq!(f(26 * 3_600_000).as_deref(), Some("26h 00m"));
    }

    #[test]
    fn sort_is_newest_first_then_unstarted_by_id() {
        let mut jobs = vec![
            job("z-none", None, None),
            job("old", Some(t(1, 0, 0)), None),
            job("a-none", None, None),
            job("new-b", Some(t(3, 0, 0)), None),
            job("new-a", Some(t(3, 0, 0)), None),
        ];
        sort_newest_first(&mut jobs);
        let ids: Vec<&str> = jobs.iter().map(|j| j.id.as_str()).collect();
        assert_eq!(ids, ["new-a", "new-b", "old", "a-none", "z-none"]);
    }

    #[test]
    fn timeline_positions_on_shared_axis() {
        let jobs = [
            job("a", Some(t(10, 0, 0)), Some(t(10, 30, 0))),
            job("b", None, Some(t(9, 0, 0))),
            job("c", Some(t(10, 30, 0)), Some(t(11, 0, 0))),
        ];
        let tl = timeline(&jobs, t(23, 0, 0), 1).unwrap();
        assert_eq!(tl.window_start, t(10, 0, 0));
        assert_eq!(tl.window_end, t(11, 0, 0));
        assert_eq!(tl.bars.len(), 2);
        assert_eq!(
            tl.bars[0],
            TimelineBar {
                index: 0,
                lane: 0,
                start: 0.0,
                end: 0.5,
                open_ended: false,
                mark: BarMark::Solid,
            }
        );
        assert_eq!(
            tl.bars[1],
            TimelineBar {
                index: 2,
                lane: 0,
                start: 0.5,
                end: 1.0,
                open_ended: false,
                mark: BarMark::Solid,
            }
        );
    }

    #[test]
    fn open_ended_run_extends_to_now() {
        let jobs = [
            job("done", Some(t(10, 0, 0)), Some(t(10, 15, 0))),
            job("running", Some(t(10, 30, 0)), None),
        ];
        let tl = timeline(&jobs, t(11, 0, 0), 1).unwrap();
        assert_eq!(tl.window_end, t(11, 0, 0));
        assert_eq!(tl.bars[0].end, 0.25);
        assert_eq!(
            tl.bars[1],
            TimelineBar {
                index: 1,
                lane: 0,
                start: 0.5,
                end: 1.0,
                open_ended: true,
                mark: BarMark::Solid,
            }
        );
    }

    #[test]
    fn zero_length_bars_get_minimum_width() {
        let jobs = [
            job("a", Some(t(10, 0, 0)), Some(t(10, 0, 0))),
            job("b", Some(t(11, 0, 0)), Some(t(11, 0, 0))),
        ];
        let tl = timeline(&jobs, t(12, 0, 0), 1).unwrap();
        assert_eq!((tl.bars[0].start, tl.bars[0].end), (0.0, 0.004));
        assert_eq!((tl.bars[1].start, tl.bars[1].end), (1.0 - 0.004, 1.0));
        // A single instantaneous run still draws.
        let one = timeline(&jobs[..1], t(12, 0, 0), 1).unwrap();
        assert_eq!((one.bars[0].start, one.bars[0].end), (0.0, 0.004));
    }

    #[test]
    fn timeline_is_none_without_start_times() {
        assert!(timeline(&[], t(1, 0, 0), 1).is_none());
        assert!(timeline(&[job("a", None, Some(t(1, 0, 0)))], t(1, 0, 0), 1).is_none());
    }

    fn on_item(id: &str, item: &str, start: DateTime<Utc>, end: DateTime<Utc>) -> JobInstance {
        JobInstance {
            item: ResourceKey {
                workspace_id: "ws".into(),
                item_id: item.into(),
            },
            ..job(id, Some(start), Some(end))
        }
    }

    #[test]
    fn few_items_get_a_lane_each_in_first_seen_order() {
        let jobs = [
            on_item("a", "pipe", t(10, 0, 0), t(10, 10, 0)),
            on_item("b", "nb", t(10, 5, 0), t(10, 20, 0)),
            on_item("c", "pipe", t(10, 30, 0), t(11, 0, 0)),
        ];
        let tl = timeline(&jobs, t(12, 0, 0), 3).unwrap();
        let ids: Vec<&str> = tl.lanes.iter().map(|k| k.item_id.as_str()).collect();
        assert_eq!(ids, ["pipe", "nb"]);
        assert_eq!(tl.lane_count(), 2);
        let lanes: Vec<usize> = tl.bars.iter().map(|b| b.lane).collect();
        assert_eq!(lanes, [0, 1, 0]);
    }

    #[test]
    fn items_past_the_lane_budget_share_one_more_lane() {
        let jobs = [
            on_item("a", "x", t(10, 0, 0), t(10, 10, 0)),
            on_item("b", "y", t(10, 5, 0), t(10, 20, 0)),
            on_item("c", "z", t(10, 30, 0), t(11, 0, 0)),
            on_item("d", "w", t(10, 40, 0), t(10, 50, 0)),
        ];
        let tl = timeline(&jobs, t(12, 0, 0), 2).unwrap();
        let ids: Vec<&str> = tl.lanes.iter().map(|k| k.item_id.as_str()).collect();
        assert_eq!(ids, ["x", "y"]);
        assert_eq!(tl.more_items, 2);
        assert_eq!(tl.lane_count(), 3);
        let lanes: Vec<usize> = tl.bars.iter().map(|b| b.lane).collect();
        assert_eq!(lanes, [0, 1, 2, 2]);
        // One item: a single shared lane with no label.
        let one = timeline(&jobs[..1], t(12, 0, 0), 3).unwrap();
        assert!(one.lanes.is_empty());
        assert_eq!(one.more_items, 0);
        assert_eq!(one.lane_count(), 1);
    }

    #[test]
    fn long_quiet_stretches_are_shortened_and_ticks_skip_them() {
        // Runs at 00:00-00:10 and 20:00-21:00: a 19h50m gap in a 21h window.
        let jobs = [
            job("a", Some(t(0, 0, 0)), Some(t(0, 10, 0))),
            job("b", Some(t(20, 0, 0)), Some(t(21, 0, 0))),
        ];
        let tl = timeline(&jobs, t(22, 0, 0), 3).unwrap();
        assert!(tl.has_compressed());
        let quiet: Vec<&AxisSegment> = tl.segments.iter().filter(|s| s.compressed).collect();
        assert_eq!(quiet.len(), 1);
        assert_eq!((quiet[0].start, quiet[0].end), (t(0, 10, 0), t(20, 0, 0)));
        // The busy hour takes most of the strip instead of a twentieth.
        let b = tl.bars[1];
        assert!(b.end - b.start > 0.6, "{b:?}");
        assert_eq!(tl.bars[0].start, 0.0);
        assert_eq!(b.end, 1.0);
        // Positions never go backwards.
        let mut last = 0.0;
        for m in (0..=21 * 60).step_by(5) {
            let p = tl.position(t(0, 0, 0) + Duration::minutes(m));
            assert!(p >= last);
            last = p;
        }
        // Ticks land in real stretches only, finer than the whole window
        // would allow, and never inside the shortened gap.
        let ticks = tl.ticks(8, 0.02, 0.0);
        assert!(!ticks.is_empty());
        assert!(
            ticks
                .iter()
                .all(|k| k.time <= t(0, 10, 0) || k.time >= t(20, 0, 0))
        );
        assert!(ticks.iter().any(|k| k.time == t(20, 30, 0)));
    }

    #[test]
    fn short_gaps_and_lone_instants_keep_a_linear_axis() {
        let jobs = [
            job("a", Some(t(10, 0, 0)), Some(t(10, 15, 0))),
            job("b", Some(t(10, 40, 0)), Some(t(11, 0, 0))),
        ];
        let tl = timeline(&jobs, t(12, 0, 0), 3).unwrap();
        assert!(!tl.has_compressed());
        assert_eq!(tl.bars[0].end, 0.25);
        // Two instants an hour apart: nothing to give the room to.
        let instants = [
            job("a", Some(t(10, 0, 0)), Some(t(10, 0, 0))),
            job("b", Some(t(11, 0, 0)), Some(t(11, 0, 0))),
        ];
        assert!(
            !timeline(&instants, t(12, 0, 0), 3)
                .unwrap()
                .has_compressed()
        );
    }

    #[test]
    fn the_window_comes_from_every_run_and_queued_runs_sit_at_now() {
        let queued = JobInstance {
            status: JobStatus::NotStarted,
            ..on_item("q", "nb", t(0, 0, 0), t(0, 0, 0))
        };
        let queued = JobInstance {
            start: None,
            end: None,
            ..queued
        };
        let jobs = [on_item("a", "pipe", t(10, 0, 0), t(10, 10, 0)), queued];
        let now = t(10, 30, 0);
        let tl = timeline(&jobs, now, 3).unwrap();
        assert_eq!(tl.window_end, now);
        assert_eq!(tl.now_at, Some(1.0));
        let q = tl.bars.iter().find(|b| b.index == 1).unwrap();
        assert_eq!(q.mark, BarMark::Queued);
        assert_eq!(q.end, 1.0);
        // Without open or queued runs the window stops at the last end.
        let done = timeline(&jobs[..1], now, 3).unwrap();
        assert_eq!(done.window_end, t(10, 10, 0));
        assert_eq!(done.now_at, None);
    }

    #[test]
    fn overlapping_marks_group_per_lane() {
        let jobs = [
            on_item("a", "x", t(10, 0, 0), t(10, 1, 0)),
            on_item("b", "x", t(10, 1, 30), t(10, 2, 0)),
            on_item("c", "x", t(11, 0, 0), t(11, 30, 0)),
            on_item("d", "y", t(10, 0, 0), t(10, 1, 0)),
        ];
        let tl = timeline(&jobs, t(12, 0, 0), 3).unwrap();
        let groups = tl.clusters(0.02);
        let ids: Vec<Vec<usize>> = groups
            .iter()
            .map(|g| g.iter().map(|&b| tl.bars[b].index).collect())
            .collect();
        assert_eq!(ids, vec![vec![0, 1], vec![2], vec![3]]);
        // With no tolerance only true overlaps group.
        assert_eq!(tl.clusters(0.0).len(), 4);
    }

    #[test]
    fn filtering_drops_hidden_bars_but_keeps_the_axis() {
        let cancelled = JobInstance {
            status: JobStatus::Cancelled,
            ..on_item("c", "gold", t(10, 0, 0), t(10, 5, 0))
        };
        let failed = JobInstance {
            status: JobStatus::Failed,
            ..on_item("f", "gold", t(10, 6, 0), t(10, 8, 0))
        };
        let jobs = [
            cancelled,
            failed,
            on_item("s", "load", t(11, 0, 0), t(11, 30, 0)),
        ];
        let mut tl = timeline(&jobs, t(12, 0, 0), 3).unwrap();
        let (start, end, lanes) = (tl.window_start, tl.window_end, tl.lanes.clone());
        tl.retain_runs(|i| jobs[i].status == JobStatus::Failed);
        assert_eq!(tl.bars.len(), 1);
        assert_eq!(tl.bars[0].mark, BarMark::FailedEnd);
        assert_eq!((tl.window_start, tl.window_end), (start, end));
        assert_eq!(tl.lanes, lanes);
        // The failed run no longer shares a count mark with the cancelled one.
        assert!(tl.clusters(0.2).iter().all(|g| g.len() == 1));
    }

    #[test]
    fn status_shapes_differ_for_every_outcome() {
        assert_eq!(
            StatusShape::for_status(&JobStatus::Completed),
            StatusShape::Dot
        );
        assert_eq!(
            StatusShape::for_status(&JobStatus::Failed),
            StatusShape::Cross
        );
        assert_eq!(
            StatusShape::for_status(&JobStatus::InProgress),
            StatusShape::Spinner
        );
        assert_eq!(
            StatusShape::for_status(&JobStatus::NotStarted),
            StatusShape::Ring
        );
        for s in [
            JobStatus::Cancelled,
            JobStatus::Deduped,
            JobStatus::Unknown("Throttled".into()),
        ] {
            assert_eq!(StatusShape::for_status(&s), StatusShape::Dash);
        }
    }

    #[test]
    fn bar_marks_differ_by_status_not_only_color() {
        assert_eq!(BarMark::for_status(&JobStatus::Completed), BarMark::Solid);
        assert_eq!(BarMark::for_status(&JobStatus::Failed), BarMark::FailedEnd);
        assert_eq!(
            BarMark::for_status(&JobStatus::InProgress),
            BarMark::OpenEnded
        );
        assert_eq!(BarMark::for_status(&JobStatus::NotStarted), BarMark::Queued);
        assert_eq!(BarMark::for_status(&JobStatus::Cancelled), BarMark::Hollow);
        assert_eq!(
            BarMark::for_status(&JobStatus::Unknown("Paused".into())),
            BarMark::Hollow
        );
        let failed = JobInstance {
            status: JobStatus::Failed,
            ..job("f", Some(t(10, 0, 0)), Some(t(10, 1, 0)))
        };
        let tl = timeline(&[failed], t(11, 0, 0), 3).unwrap();
        assert_eq!(tl.bars[0].mark, BarMark::FailedEnd);
    }

    #[test]
    fn axis_ticks_land_on_whole_hours_inside_the_window() {
        // 15:00 sits within 5% of the 15:10 end label, so it is skipped.
        let ticks = axis_ticks(t(9, 40, 0), t(15, 10, 0), 8, 0.05);
        let hours: Vec<String> = ticks
            .iter()
            .map(|k| k.time.format("%H:%M").to_string())
            .collect();
        assert_eq!(
            hours,
            ["10:00", "11:00", "12:00", "13:00", "14:00"].map(String::from)
        );
        assert!(ticks.iter().all(|k| k.at > 0.0 && k.at < 1.0));
        assert!(ticks.windows(2).all(|w| w[0].at < w[1].at));
    }

    #[test]
    fn axis_ticks_widen_the_step_and_skip_the_edges() {
        // 24 hours with at most 6 ticks: a 6-hour step.
        let ticks = axis_ticks(t(0, 0, 0), t(0, 0, 0) + Duration::hours(24), 6, 0.05);
        let hours: Vec<String> = ticks
            .iter()
            .map(|k| k.time.format("%H:%M").to_string())
            .collect();
        assert_eq!(hours, ["06:00", "12:00", "18:00"].map(String::from));
        // A tick right next to an end label is dropped.
        let near = axis_ticks(t(9, 58, 0), t(12, 0, 0), 8, 0.05);
        assert!(near.iter().all(|k| k.time != t(10, 0, 0)));
        assert!(axis_ticks(t(9, 0, 0), t(9, 0, 0), 8, 0.05).is_empty());
    }

    #[test]
    fn only_failed_and_moving_runs_get_colour() {
        assert_eq!(BarTone::for_status(&JobStatus::Completed), BarTone::Neutral);
        assert_eq!(BarTone::for_status(&JobStatus::Cancelled), BarTone::Neutral);
        assert_eq!(BarTone::for_status(&JobStatus::Failed), BarTone::Failed);
        assert_eq!(BarTone::for_status(&JobStatus::InProgress), BarTone::Active);
        assert_eq!(BarTone::for_status(&JobStatus::NotStarted), BarTone::Active);
    }
}
