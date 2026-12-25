//! What a capture has collected so far: bounded, in order, each event once.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use super::parse::{ProfilerEvent, RingSnapshot, has_sequence, parse_event, piece_key};
use super::session::{PROFILER_MARKER, PROFILER_SESSION_PREFIX};
use super::statement::normalized_statement;

pub const DEFAULT_EVENT_CAP: usize = 10_000;
pub const MAX_EVENT_CAP: usize = 100_000;
/// Memory a capture may hold, whatever its event cap.
pub const MAX_BUFFER_BYTES: usize = 128 * 1024 * 1024;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CaptureCounts {
    /// Events in the list now.
    pub kept: usize,
    /// Older events let go to stay within the limits.
    pub let_go: u64,
    /// Events the server overwrote or dropped before SQLly could read them.
    pub missed: u64,
    /// Events that arrived while paused.
    pub skipped: u64,
    /// Events whose document could not be read.
    pub unreadable: u64,
}

#[derive(Debug)]
pub struct CaptureBuffer {
    /// Shared, so a reader can take the list and let go of the buffer.
    events: VecDeque<Arc<ProfilerEvent>>,
    bytes: usize,
    cap: usize,
    next_id: u64,
    revision: u64,
    let_go: u64,
    skipped: u64,
    unreadable: u64,
    /// Keys of the last read, in ring order.
    last_keys: Vec<u64>,
    first_read_done: bool,
    /// The session was made for this capture, so its totals count from zero.
    own_session: bool,
    first_total: u64,
    last_total: u64,
    seen_total: u64,
    first_dropped: u64,
    last_dropped: u64,
}

impl CaptureBuffer {
    /// `own_session`: the capture created its session. Watching a session
    /// that was already running starts from what is in its ring, and what it
    /// lost earlier is not this capture's loss.
    pub fn new(cap: usize, own_session: bool) -> Self {
        Self {
            events: VecDeque::new(),
            bytes: 0,
            cap: cap.clamp(1, MAX_EVENT_CAP),
            next_id: 1,
            revision: 0,
            let_go: 0,
            skipped: 0,
            unreadable: 0,
            last_keys: Vec::new(),
            first_read_done: false,
            own_session,
            first_total: 0,
            last_total: 0,
            seen_total: 0,
            first_dropped: 0,
            last_dropped: 0,
        }
    }

    /// Take in one read of the ring. `paused` keeps count without keeping
    /// the events. Returns how many events were new.
    pub fn ingest(&mut self, ring: &RingSnapshot<'_>, dropped: u64, paused: bool) -> usize {
        let keys: Vec<u64> = ring.pieces.iter().map(|piece| piece_key(piece)).collect();
        let fresh: Vec<usize> = if ring.pieces.iter().all(|piece| has_sequence(piece)) {
            // Every event is unique, and one that left the ring never comes
            // back, so "not in the last read" is exactly "new", whatever
            // order the server's buffers were flushed in.
            let before: HashSet<u64> = self.last_keys.iter().copied().collect();
            (0..keys.len())
                .filter(|ix| !before.contains(&keys[*ix]))
                .collect()
        } else {
            // Without sequence numbers two events can look the same. The
            // ring only drops from the front and adds at the back, so what
            // follows the longest overlap with the last read is new.
            (overlap(&self.last_keys, &keys)..keys.len()).collect()
        };

        if let Some(total) = ring.total_processed {
            if !self.first_read_done && !self.own_session {
                self.first_total = total.saturating_sub(keys.len() as u64);
            }
            // A smaller total means the session was restarted under us.
            if total < self.last_total {
                self.first_total = 0;
                self.seen_total = 0;
            }
            self.last_total = total;
        }
        if !self.first_read_done && !self.own_session {
            self.first_dropped = dropped;
        }
        self.last_dropped = dropped.max(self.last_dropped);
        self.first_read_done = true;
        self.seen_total += fresh.len() as u64;
        self.last_keys = keys;

        for ix in &fresh {
            if paused {
                self.skipped += 1;
                continue;
            }
            match parse_event(ring.pieces[*ix]) {
                Some(event) if is_own_statement(&event.text) => {}
                Some(event) => self.push(event),
                None => self.unreadable += 1,
            }
        }
        if !fresh.is_empty() {
            self.revision += 1;
        }
        fresh.len()
    }

    fn push(&mut self, mut event: ProfilerEvent) {
        event.id = self.next_id;
        self.next_id += 1;
        self.bytes += event.stored_bytes();
        self.events.push_back(Arc::new(event));
        self.trim();
    }

    fn trim(&mut self) {
        while self.events.len() > self.cap
            || (self.bytes > MAX_BUFFER_BYTES && self.events.len() > 1)
        {
            if let Some(old) = self.events.pop_front() {
                self.bytes = self.bytes.saturating_sub(old.stored_bytes());
                self.let_go += 1;
            }
        }
    }

    /// Empty the list. Counting and de-duplication carry on, so events still
    /// in the server's ring do not come back.
    pub fn clear(&mut self) {
        self.events.clear();
        self.bytes = 0;
        self.let_go = 0;
        self.skipped = 0;
        self.unreadable = 0;
        self.first_total = self.last_total;
        self.seen_total = 0;
        self.first_dropped = self.last_dropped;
        self.revision += 1;
    }

    pub fn events(&self) -> &VecDeque<Arc<ProfilerEvent>> {
        &self.events
    }

    pub fn event(&self, id: u64) -> Option<&ProfilerEvent> {
        let ix = self.events.binary_search_by_key(&id, |e| e.id).ok()?;
        self.events.get(ix).map(Arc::as_ref)
    }

    /// Moves whenever the list does.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn counts(&self) -> CaptureCounts {
        CaptureCounts {
            kept: self.events.len(),
            let_go: self.let_go,
            missed: self
                .last_total
                .saturating_sub(self.first_total)
                .saturating_sub(self.seen_total)
                + self.last_dropped.saturating_sub(self.first_dropped),
            skipped: self.skipped,
            unreadable: self.unreadable,
        }
    }

    /// A finished capture from a file, with what it is known to lack.
    pub fn from_file(events: Vec<ProfilerEvent>, lost: CaptureCounts) -> Self {
        let mut buffer = Self::new(MAX_EVENT_CAP, true);
        buffer.last_total = lost.missed;
        buffer.let_go = lost.let_go;
        buffer.unreadable = lost.unreadable;
        for event in events {
            buffer.push(event);
        }
        buffer.revision = 1;
        buffer
    }
}

/// The profiler watching itself: its reads carry the marker, and the scripts
/// that start and remove a session name it. One statement of a batch arrives
/// without the batch's leading comment, so either is enough.
fn is_own_statement(text: &str) -> bool {
    text.contains(PROFILER_MARKER) || text.contains(PROFILER_SESSION_PREFIX)
}

/// Length of the longest end of `before` that `now` starts with.
fn overlap(before: &[u64], now: &[u64]) -> usize {
    // Prefix function of `now`, run over `before`.
    let mut fallback = vec![0usize; now.len()];
    let mut k = 0;
    for ix in 1..now.len() {
        while k > 0 && now[ix] != now[k] {
            k = fallback[k - 1];
        }
        if now[ix] == now[k] {
            k += 1;
        }
        fallback[ix] = k;
    }
    let mut matched = 0;
    for key in before {
        while matched > 0 && (matched == now.len() || now[matched] != *key) {
            matched = fallback[matched - 1];
        }
        if matched < now.len() && now[matched] == *key {
            matched += 1;
        }
    }
    matched
}

/// Filter over what is already captured. Every word must appear somewhere in
/// the event; case does not matter.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EventFilter {
    words: Vec<String>,
}

impl EventFilter {
    pub fn new(text: &str) -> Self {
        Self {
            words: text.split_whitespace().map(str::to_lowercase).collect(),
        }
    }

    pub fn matches(&self, event: &ProfilerEvent) -> bool {
        self.words.iter().all(|word| {
            [&event.text, &event.name]
                .into_iter()
                .chain(
                    [
                        &event.database,
                        &event.application,
                        &event.login,
                        &event.host,
                        &event.object_name,
                    ]
                    .into_iter()
                    .flatten(),
                )
                .any(|value| value.to_lowercase().contains(word))
                || event.error_number.is_some_and(|n| n.to_string() == *word)
                || event.session_id.is_some_and(|n| n.to_string() == *word)
        })
    }
}

/// Runs of the same statement with different values.
#[derive(Debug, Clone, PartialEq)]
pub struct StatementGroup {
    /// The statement with its values taken out.
    pub statement: String,
    pub runs: u64,
    /// Most runs one session made with under a second between them. A high
    /// number is the shape of an N+1 loop.
    pub longest_burst: u64,
    pub total_duration_us: i64,
    pub max_duration_us: i64,
    pub total_cpu_us: i64,
    pub total_reads: i64,
    /// The latest event of the group.
    pub last_event_id: u64,
}

impl StatementGroup {
    pub fn average_duration_us(&self) -> i64 {
        self.total_duration_us / i64::try_from(self.runs.max(1)).unwrap_or(i64::MAX)
    }
}

/// Group finished work by statement, the most total time first. With a
/// capture that lists statements inside batches, those are grouped on their
/// own and so is the batch around them.
pub fn group_events<'a>(
    events: impl IntoIterator<Item = &'a ProfilerEvent>,
) -> Vec<StatementGroup> {
    struct Building {
        group: StatementGroup,
        // Per session: last time (µs) and length of the current burst.
        bursts: HashMap<i64, (i64, u64)>,
    }
    let mut groups: HashMap<String, Building> = HashMap::new();
    for event in events {
        if event.text.is_empty() {
            continue;
        }
        let statement = normalized_statement(&event.text);
        let building = groups.entry(statement.clone()).or_insert_with(|| Building {
            group: StatementGroup {
                statement,
                runs: 0,
                longest_burst: 0,
                total_duration_us: 0,
                max_duration_us: 0,
                total_cpu_us: 0,
                total_reads: 0,
                last_event_id: event.id,
            },
            bursts: HashMap::new(),
        });
        let duration = event.duration_us.unwrap_or(0);
        let group = &mut building.group;
        group.runs += 1;
        group.total_duration_us = group.total_duration_us.saturating_add(duration);
        group.max_duration_us = group.max_duration_us.max(duration);
        group.total_cpu_us = group.total_cpu_us.saturating_add(event.cpu_us.unwrap_or(0));
        group.total_reads = group
            .total_reads
            .saturating_add(event.logical_reads.unwrap_or(0));
        group.last_event_id = event.id;
        if let (Some(session), Some(time)) = (event.session_id, event.time()) {
            let now = time.timestamp_micros();
            let burst = building.bursts.entry(session).or_insert((now, 0));
            burst.1 = if (now - burst.0).abs() < 1_000_000 {
                burst.1 + 1
            } else {
                1
            };
            burst.0 = now;
            group.longest_burst = group.longest_burst.max(burst.1);
        }
    }
    let mut groups: Vec<StatementGroup> = groups.into_values().map(|b| b.group).collect();
    groups.sort_by(|a, b| {
        b.total_duration_us
            .cmp(&a.total_duration_us)
            .then(b.runs.cmp(&a.runs))
            .then_with(|| a.statement.cmp(&b.statement))
    });
    groups
}

#[cfg(test)]
mod tests {
    use super::super::parse::read_ring;
    use super::*;

    fn event(sequence: Option<u64>, text: &str) -> String {
        let sequence = sequence.map_or(String::new(), |n| {
            format!("<action name=\"event_sequence\"><value>{n}</value></action>")
        });
        format!(
            "<event name=\"sql_batch_completed\" timestamp=\"2026-12-24T00:00:00Z\"><data name=\"batch_text\"><value>{text}</value></data>{sequence}</event>"
        )
    }

    fn ring(total: u64, events: &[String]) -> String {
        format!(
            "<RingBufferTarget truncated=\"0\" totalEventsProcessed=\"{total}\" eventCount=\"{}\">{}</RingBufferTarget>",
            events.len(),
            events.concat()
        )
    }

    fn texts(buffer: &CaptureBuffer) -> Vec<&str> {
        buffer.events().iter().map(|e| e.text.as_str()).collect()
    }

    #[test]
    fn the_profilers_own_statements_are_recognized_without_the_batch_comment() {
        use crate::admin::query_profiler::session;
        let scope = session::ProfilerScope::Server;
        for sql in [
            session::read_ring_sql(scope, "app_errors"),
            session::list_sessions_sql(scope),
            session::drop_session_sql(scope, &session::new_session_name()),
        ] {
            let statement = sql.trim_start_matches("/* SQLly query profiler */").trim();
            assert!(is_own_statement(statement), "{statement}");
        }
        assert!(!is_own_statement("SELECT * FROM dbo.Profiler_Runs"));
    }

    fn feed(buffer: &mut CaptureBuffer, document: &str) -> usize {
        buffer.ingest(&read_ring(document).unwrap(), 0, false)
    }

    // https://github.com/microsoft/vscode-mssql/issues/23315
    #[test]
    fn every_event_is_listed_once_even_out_of_order() {
        let mut buffer = CaptureBuffer::new(100, true);
        let (a, b, c, d) = (
            event(Some(1), "a"),
            event(Some(2), "b"),
            event(Some(3), "c"),
            event(Some(4), "d"),
        );
        assert_eq!(feed(&mut buffer, &ring(2, &[a.clone(), c.clone()])), 2);
        // `b` was flushed late, after `c` had already been read.
        assert_eq!(
            feed(&mut buffer, &ring(3, &[a.clone(), c.clone(), b.clone()])),
            1
        );
        assert_eq!(feed(&mut buffer, &ring(3, &[a, c.clone(), b.clone()])), 0);
        assert_eq!(feed(&mut buffer, &ring(4, &[c, b, d])), 1);
        assert_eq!(texts(&buffer), ["a", "c", "b", "d"]);
        assert_eq!(buffer.counts().missed, 0);
    }

    #[test]
    fn identical_events_without_a_sequence_are_all_listed() {
        let mut buffer = CaptureBuffer::new(100, false);
        let (a, b) = (event(None, "a"), event(None, "b"));
        feed(&mut buffer, &ring(3, &[a.clone(), a.clone(), b.clone()]));
        feed(
            &mut buffer,
            &ring(5, &[a.clone(), b.clone(), a.clone(), a.clone()]),
        );
        assert_eq!(texts(&buffer), ["a", "a", "b", "a", "a"]);
        assert_eq!(buffer.counts().missed, 0);
    }

    #[test]
    fn overwritten_events_are_counted() {
        let mut buffer = CaptureBuffer::new(100, true);
        feed(&mut buffer, &ring(5, &[event(Some(5), "e")]));
        assert_eq!(buffer.counts().missed, 4);
        feed(&mut buffer, &ring(9, &[event(Some(9), "i")]));
        assert_eq!(buffer.counts().missed, 7);
        buffer.ingest(
            &read_ring(&ring(9, &[event(Some(9), "i")])).unwrap(),
            2,
            false,
        );
        assert_eq!(buffer.counts().missed, 9);
    }

    #[test]
    fn a_watched_session_starts_counting_when_watching_starts() {
        let mut buffer = CaptureBuffer::new(100, false);
        buffer.ingest(
            &read_ring(&ring(900, &[event(Some(900), "x")])).unwrap(),
            50,
            false,
        );
        assert_eq!(buffer.counts().missed, 0);
    }

    #[test]
    fn a_busy_server_cannot_grow_the_list_past_its_cap() {
        let mut buffer = CaptureBuffer::new(1_000, true);
        for round in 0..50u64 {
            let events: Vec<String> = (0..500)
                .map(|n| event(Some(round * 500 + n + 1), "SELECT 1"))
                .collect();
            feed(&mut buffer, &ring((round + 1) * 500, &events));
        }
        let counts = buffer.counts();
        assert_eq!(counts.kept, 1_000);
        assert_eq!(counts.let_go, 24_000);
        assert_eq!(counts.missed, 0);
        assert_eq!(buffer.events().front().unwrap().id, 24_001);
        assert!(buffer.event(25_000).is_some());
        assert!(buffer.event(24_000).is_none());
    }

    #[test]
    fn pause_counts_and_clear_does_not_bring_events_back() {
        let mut buffer = CaptureBuffer::new(10, true);
        let (a, b) = (event(Some(1), "a"), event(Some(2), "b"));
        feed(&mut buffer, &ring(1, std::slice::from_ref(&a)));
        buffer.clear();
        feed(&mut buffer, &ring(1, std::slice::from_ref(&a)));
        assert!(buffer.events().is_empty());
        buffer.ingest(
            &read_ring(&ring(2, &[a.clone(), b.clone()])).unwrap(),
            0,
            true,
        );
        assert_eq!(buffer.counts().skipped, 1);
        feed(&mut buffer, &ring(2, &[a, b]));
        assert!(buffer.events().is_empty(), "paused events stay skipped");
        assert_eq!(buffer.counts().missed, 0);
    }

    #[test]
    fn the_profiler_leaves_itself_out() {
        let mut buffer = CaptureBuffer::new(10, true);
        feed(
            &mut buffer,
            &ring(1, &[event(Some(1), "/* SQLly query profiler */ SELECT 1")]),
        );
        assert!(buffer.events().is_empty());
        assert_eq!(buffer.counts(), CaptureCounts::default());
    }

    #[test]
    fn repeated_lookups_group_into_one_burst() {
        let lookup = |id: u64, ms: u32| ProfilerEvent {
            id,
            timestamp: format!("2026-12-24T00:00:00.{ms:03}Z"),
            text: format!(
                "exec sp_executesql N'SELECT * FROM Lines WHERE OrderId=@p',N'@p int',@p={id}"
            ),
            duration_us: Some(100),
            logical_reads: Some(3),
            session_id: Some(55),
            ..Default::default()
        };
        let mut events: Vec<ProfilerEvent> = (0..40).map(|n| lookup(n, n as u32 * 5)).collect();
        events.push(ProfilerEvent {
            id: 99,
            text: "SELECT * FROM Orders".into(),
            duration_us: Some(9_000),
            ..Default::default()
        });
        let groups = group_events(&events);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].statement, "SELECT * FROM Orders");
        assert_eq!(groups[1].runs, 40);
        assert_eq!(groups[1].longest_burst, 40);
        assert_eq!(groups[1].total_reads, 120);
        assert_eq!(groups[1].average_duration_us(), 100);
    }

    #[test]
    fn the_quick_filter_needs_every_word_somewhere() {
        let event = ProfilerEvent {
            text: "SELECT * FROM Orders".into(),
            application: Some("Web".into()),
            session_id: Some(61),
            ..Default::default()
        };
        assert!(EventFilter::new("orders web 61").matches(&event));
        assert!(!EventFilter::new("orders api").matches(&event));
        assert!(EventFilter::new("  ").matches(&event));
    }
}
