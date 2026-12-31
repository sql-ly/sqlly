//! Value completion for KQL comparisons: `State == "`, `State in (`,
//! `Name has '`, `Level != `, `Path startswith @"`.
//!
//! It mirrors the SQL editor's value lookup (`sqlly_services::intellisense::
//! value_lookup` plus the editor's `ValueCompletionsRequested` round trip):
//! the completion engine never talks to the cluster. When the caret sits in a
//! value position of a column that comes straight from a table, it returns a
//! [`KqlValueRequest`] holding a bounded sampling query; the app runs it
//! (after the editor's debounce, one request at a time, read-only), stores
//! the rows in the [`KqlValueCatalog`] under the request's key, and the next
//! completion turns them into items with [`value_items`].
//!
//! Unlike SQL's `SELECT DISTINCT TOP 100`, a Kusto table can hold billions of
//! rows, so the query never scans the table: it keeps the time filter the
//! user's own pipeline already applies, takes at most [`SAMPLE_ROWS`] rows,
//! and counts values within that sample. Results are therefore labelled
//! "sampled", never presented as the column's complete value set.
//!
//! The typed text narrows the sample on the server (`contains`) only when the
//! pipeline has a time filter to bound that search. Without one, a `contains`
//! ahead of `take` would read the whole table, so the request samples the
//! table as it is (one request per column, whatever is typed) and the popup
//! narrows the sampled values locally.
//!
//! One request runs per tab: [`KqlValueCatalog::begin_flight`] hands the app
//! a [`SampleFlight`] and cancels the one before it, so a position the user
//! has typed past stops costing the cluster anything.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use super::analysis::{ColumnOrigin, ValueSlot};
use super::complete::quote_name;
use super::schema::KqlType;
use crate::intellisense::{CompletionItem, CompletionKind, CompletionSource};

/// Rows read from the table per sampling request.
pub const SAMPLE_ROWS: usize = 10_000;
/// Distinct values returned per request, most frequent first.
pub const TOP_VALUES: usize = 50;
/// Sampled sets kept per connection before the least recently used is dropped
/// (the SQL value-lookup cache uses the same cap).
pub const CATALOG_CAP: usize = 100;
/// Server timeout the app should send with a sampling request.
pub const SAMPLE_TIMEOUT_SECS: u64 = 10;
/// How long the caret must rest in a value position before the editor sends
/// the request; typing faster than this sends nothing.
pub const REQUEST_DEBOUNCE_MS: u64 = 350;

/// A sampling query the app should run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KqlValueRequest {
    /// Catalog key the result is stored under.
    pub key: String,
    /// The bounded KQL to run, read-only.
    pub query: String,
    pub table: String,
    pub column: String,
    pub column_type: KqlType,
    /// The typed text the server-side filter narrows to ("" for none).
    pub partial: String,
}

/// One sampled value and how often it appeared in the sample.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SampledValue {
    pub value: String,
    pub count: u64,
}

/// The values one request returned.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SampledValues {
    pub values: Vec<SampledValue>,
    /// The request's row bound, for the label ("sampled from up to N rows").
    pub sample_rows: usize,
}

/// The sampled value sets of one connection, keyed by [`KqlValueRequest::key`].
/// Shared between the editor and the app; cleared on disconnect and on a
/// schema refresh.
#[derive(Debug, Default)]
pub struct KqlValueCatalog {
    inner: Mutex<(HashMap<String, SampledValues>, VecDeque<String>)>,
    /// The sampling request in flight for this tab: `(key, its flight)`.
    flight: Mutex<Option<(String, Arc<SampleFlight>)>>,
}

/// One sampling request in flight. The app runs the query while awaiting
/// [`SampleFlight::cancelled`]; the editor cancels it when a newer request
/// supersedes it, the database changes or the tab goes away.
#[derive(Debug, Default)]
pub struct SampleFlight {
    cancelled: AtomicBool,
    waker: Mutex<Option<Waker>>,
}

impl SampleFlight {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        if let Ok(mut waker) = self.waker.lock()
            && let Some(waker) = waker.take()
        {
            waker.wake();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// Resolves once the flight is cancelled (never, when it is not).
    pub fn cancelled(&self) -> FlightCancelled<'_> {
        FlightCancelled(self)
    }
}

/// The future behind [`SampleFlight::cancelled`].
pub struct FlightCancelled<'a>(&'a SampleFlight);

impl Future for FlightCancelled<'_> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.0.is_cancelled() {
            return Poll::Ready(());
        }
        if let Ok(mut waker) = self.0.waker.lock() {
            *waker = Some(cx.waker().clone());
        }
        // A cancel between the first check and storing the waker would
        // otherwise be missed.
        if self.0.is_cancelled() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

impl KqlValueCatalog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, key: &str) -> Option<SampledValues> {
        let mut guard = self.inner.lock().ok()?;
        let (map, order) = &mut *guard;
        let hit = map.get(key).cloned()?;
        if let Some(pos) = order.iter().position(|k| k == key) {
            order.remove(pos);
        }
        order.push_back(key.to_string());
        Some(hit)
    }

    pub fn contains(&self, key: &str) -> bool {
        self.inner.lock().is_ok_and(|g| g.0.contains_key(key))
    }

    pub fn insert(&self, key: impl Into<String>, values: SampledValues) {
        let key = key.into();
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        let (map, order) = &mut *guard;
        if let Some(pos) = order.iter().position(|k| *k == key) {
            order.remove(pos);
        }
        order.push_back(key.clone());
        map.insert(key, values);
        while order.len() > CATALOG_CAP {
            if let Some(old) = order.pop_front() {
                map.remove(&old);
            }
        }
    }

    /// Every value already sampled for `column` of the table read through
    /// `source_expr`, merged across time filters and typed partials, most
    /// frequent first. Reads the cache only: it never asks for a sample.
    pub fn sampled_for_column(&self, source_expr: &str, column: &str) -> Vec<SampledValue> {
        let Ok(guard) = self.inner.lock() else {
            return Vec::new();
        };
        let prefix = format!("{source_expr}|{column}|");
        let mut merged: HashMap<String, u64> = HashMap::new();
        for (key, sampled) in guard.0.iter() {
            if !key.starts_with(&prefix) {
                continue;
            }
            for v in &sampled.values {
                let count = merged.entry(v.value.clone()).or_insert(0);
                *count = (*count).max(v.count);
            }
        }
        let mut out: Vec<SampledValue> = merged
            .into_iter()
            .map(|(value, count)| SampledValue { value, count })
            .collect();
        out.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.value.cmp(&b.value)));
        out
    }

    pub fn clear(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.0.clear();
            guard.1.clear();
        }
    }

    /// Starts the flight for `key`, cancelling whichever request was in
    /// flight before it: one sampling query per tab at a time.
    pub fn begin_flight(&self, key: &str) -> Arc<SampleFlight> {
        let flight = Arc::new(SampleFlight::default());
        if let Ok(mut current) = self.flight.lock()
            && let Some((_, old)) = current.replace((key.to_string(), flight.clone()))
        {
            old.cancel();
        }
        flight
    }

    /// The flight in progress for `key`, when that is still the current one.
    pub fn flight(&self, key: &str) -> Option<Arc<SampleFlight>> {
        let current = self.flight.lock().ok()?;
        current
            .as_ref()
            .filter(|(k, _)| k == key)
            .map(|(_, flight)| flight.clone())
    }

    /// Marks the flight for `key` finished (answered, failed or timed out).
    pub fn end_flight(&self, key: &str) {
        if let Ok(mut current) = self.flight.lock()
            && current.as_ref().is_some_and(|(k, _)| k == key)
        {
            *current = None;
        }
    }

    /// Cancels the request in flight, if any (the tab closed or moved to
    /// another database).
    pub fn cancel_flight(&self) {
        if let Ok(mut current) = self.flight.lock()
            && let Some((_, flight)) = current.take()
        {
            flight.cancel();
        }
    }

    pub fn len(&self) -> usize {
        self.inner.lock().map_or(0, |g| g.0.len())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A KQL string literal for `value`, in the quote style the user started
/// (`"` by default). Backslash, the quote and control characters are escaped,
/// so a stored value can never end the literal early.
///
/// The escaping itself is `sqlly_lang::kql::json_path::string_literal`'s (the
/// one KQL escaper); this only re-dresses its single-quoted result when the
/// user opened the literal with `"`.
pub fn kql_string_literal(value: &str, quote: char) -> String {
    let single = sqlly_lang::kql::json_path::string_literal(value);
    if quote == '\'' {
        return single;
    }
    let body = &single[1..single.len() - 1];
    let mut out = String::with_capacity(body.len() + 2);
    out.push('"');
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        match c {
            // Every backslash in the escaper's output starts a two-character
            // escape; only `\'` needs no escape between double quotes.
            '\\' => match chars.next() {
                Some('\'') => out.push('\''),
                Some(next) => {
                    out.push('\\');
                    out.push(next);
                }
                None => out.push('\\'),
            },
            '"' => out.push_str("\\\""),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The literal a sampled value inserts as, for a column of type `ty`.
pub fn value_literal(value: &str, ty: KqlType, quote: Option<char>) -> String {
    let plain_number = |v: &str| {
        let v = v.trim();
        !v.is_empty() && v.parse::<f64>().is_ok() && !v.contains(['x', 'X', 'n', 'N', 'i', 'I'])
    };
    match ty {
        KqlType::Long | KqlType::Int | KqlType::Real | KqlType::Decimal
            if plain_number(value) && quote.is_none() =>
        {
            value.trim().to_string()
        }
        KqlType::Bool
            if quote.is_none()
                && matches!(value.trim().to_ascii_lowercase().as_str(), "true" | "false") =>
        {
            value.trim().to_ascii_lowercase()
        }
        KqlType::DateTime if quote.is_none() && safe_literal_body(value) => {
            format!("datetime({})", value.trim())
        }
        KqlType::TimeSpan if quote.is_none() && safe_literal_body(value) => {
            format!("time({})", value.trim())
        }
        KqlType::Guid if quote.is_none() && safe_literal_body(value) => {
            format!("guid({})", value.trim())
        }
        _ => kql_string_literal(value, quote.unwrap_or('"')),
    }
}

/// Text that can sit inside `datetime(…)` without ending it early.
fn safe_literal_body(value: &str) -> bool {
    let v = value.trim();
    !v.is_empty()
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | ':' | '.' | '+' | ' '))
}

/// Where the value request reads from: the column's own table and the
/// pipeline's time filters on that table.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SampleSource {
    /// The source expression (`T`, `cluster('c').database('d').T`).
    pub source_expr: String,
    pub table: String,
    /// `where` predicates from the user's pipeline that only constrain the
    /// table's datetime columns, verbatim, in order.
    pub time_filters: Vec<String>,
}

/// Builds the sampling request for `slot`, or `None` when the column is not
/// a plain table column (computed by `extend`, renamed, aggregated: sampling
/// the table would not answer for it).
pub fn build_value_request(slot: &ValueSlot, source: &SampleSource) -> Option<KqlValueRequest> {
    let ColumnOrigin::Table { table, column } = &slot.column.origin else {
        return None;
    };
    if *table != source.table || source.source_expr.is_empty() {
        return None;
    }
    let col = quote_name(column);
    let mut query = source.source_expr.clone();
    for filter in &source.time_filters {
        query.push_str("\n| where ");
        query.push_str(filter);
    }
    // Narrowing on the server is safe only inside the pipeline's own time
    // window. With no time filter, `contains` ahead of `take` reads the whole
    // table, and every keystroke would be a new scan: sample the table as it
    // is instead (one key per column) and let the popup narrow the values.
    let partial = if source.time_filters.is_empty() {
        String::new()
    } else {
        slot.partial.trim().to_string()
    };
    if !partial.is_empty() {
        query.push_str(&format!(
            "\n| where tostring({col}) contains {}",
            kql_string_literal(&partial, '"')
        ));
    }
    // The service refuses two result columns of one name, and a group key of
    // type dynamic.
    let count = if column == "n" { "n_" } else { "n" };
    let key = if slot.column.ty == KqlType::Dynamic {
        format!("{col} = tostring({col})")
    } else {
        col.clone()
    };
    query.push_str(&format!(
        "\n| take {SAMPLE_ROWS}\n| summarize {count} = count() by {key}\n| top {TOP_VALUES} by {count} desc"
    ));
    let key = format!(
        "{}|{}|{}|{}",
        source.source_expr,
        column,
        source.time_filters.join(" and "),
        partial.to_lowercase()
    );
    Some(KqlValueRequest {
        key,
        query,
        table: table.clone(),
        column: column.clone(),
        column_type: slot.column.ty,
        partial,
    })
}

/// Completion items for sampled `values` at `slot`, filtered by the typed
/// partial (case-insensitive substring, like the SQL popup), most frequent
/// first. Each replaces from the opening quote (or the typed word) to the
/// caret.
pub fn value_items(slot: &ValueSlot, values: &SampledValues, cursor: usize) -> Vec<CompletionItem> {
    let partial = slot.partial.to_lowercase();
    values
        .values
        .iter()
        .filter(|v| partial.is_empty() || v.value.to_lowercase().contains(&partial))
        .take(100)
        .enumerate()
        .map(|(i, v)| CompletionItem {
            label: v.value.clone(),
            insert_text: value_literal(&v.value, slot.column.ty, slot.quote),
            kind: CompletionKind::Value,
            source: CompletionSource::LiveMetadata,
            score: 1000 - i as i32,
            // How often the value came up, digits grouped; the sample size is
            // said once, under the popup, not on every row.
            detail: format!("sampled · {}", group_digits(v.count)),
            replace_span: Some((slot.replace_start, cursor)),
        })
        .collect()
}

/// `n` with its digits grouped in threes (`1,372`).
pub fn group_digits(n: impl std::fmt::Display) -> String {
    let digits = n.to_string();
    let (sign, digits) = match digits.strip_prefix('-') {
        Some(rest) => ("-", rest.to_string()),
        None => ("", digits),
    };
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    format!("{sign}{out}")
}

/// Rows from the sampling query (`[value, n]` pairs as text) as sampled values.
/// Empty and null values are dropped.
pub fn sampled_values_from_rows<'a>(
    rows: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> SampledValues {
    let values = rows
        .into_iter()
        .filter(|(v, _)| !v.is_empty())
        .map(|(v, n)| SampledValue {
            value: v.to_string(),
            count: n.trim().parse().unwrap_or(0),
        })
        .collect();
    SampledValues {
        values,
        sample_rows: SAMPLE_ROWS,
    }
}

/// Literal templates for a value position before anything is sampled.
pub fn template_items(slot: &ValueSlot, cursor: usize) -> Vec<CompletionItem> {
    let span = Some((slot.replace_start, cursor));
    let item = |label: &str, insert: &str, detail: &str, score: i32| CompletionItem {
        label: label.to_string(),
        insert_text: insert.to_string(),
        kind: CompletionKind::Value,
        source: CompletionSource::Inferred,
        score,
        detail: detail.to_string(),
        replace_span: span,
    };
    if slot.quote.is_some() {
        return Vec::new();
    }
    match slot.column.ty {
        KqlType::String | KqlType::Dynamic | KqlType::Unknown => {
            vec![item("\"\"", "\"\"", "string literal", 92)]
        }
        KqlType::Bool => vec![
            item("true", "true", "bool", 92),
            item("false", "false", "bool", 91),
        ],
        KqlType::DateTime => vec![
            item("ago(1d)", "ago(1d)", "datetime", 92),
            item("now()", "now()", "datetime", 91),
            item("datetime()", "datetime()", "datetime literal", 90),
        ],
        KqlType::TimeSpan => vec![item("1h", "1h", "timespan", 92)],
        KqlType::Guid => vec![item("guid()", "guid()", "guid literal", 92)],
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kql::analysis::ScopeColumn;

    fn slot(ty: KqlType, partial: &str, quote: Option<char>) -> ValueSlot {
        ValueSlot {
            column: ScopeColumn {
                name: "State".into(),
                ty,
                origin: ColumnOrigin::Table {
                    table: "StormEvents".into(),
                    column: "State".into(),
                },
            },
            operator: "==".into(),
            partial: partial.into(),
            quote,
            list: false,
            replace_start: 30,
        }
    }

    fn source(filters: &[&str]) -> SampleSource {
        SampleSource {
            source_expr: "StormEvents".into(),
            table: "StormEvents".into(),
            time_filters: filters.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn request_is_bounded_and_keeps_the_time_filter() {
        let req = build_value_request(
            &slot(KqlType::String, "", None),
            &source(&["StartTime > ago(7d)"]),
        )
        .unwrap();
        assert_eq!(
            req.query,
            "StormEvents\n| where StartTime > ago(7d)\n| take 10000\n| summarize n = count() by State\n| top 50 by n desc"
        );
        let timed = source(&["StartTime > ago(7d)"]);
        let req = build_value_request(&slot(KqlType::String, "te\"x", Some('"')), &timed).unwrap();
        assert!(
            req.query
                .contains("| where tostring(State) contains \"te\\\"x\"\n| take 10000")
        );
        assert_ne!(
            req.key,
            build_value_request(&slot(KqlType::String, "", None), &timed)
                .unwrap()
                .key
        );
    }

    #[test]
    fn typed_text_never_scans_a_table_with_no_time_filter() {
        let empty = build_value_request(&slot(KqlType::String, "", None), &source(&[])).unwrap();
        for partial in ["t", "te", "tex", "texas"] {
            let req = build_value_request(&slot(KqlType::String, partial, Some('"')), &source(&[]))
                .unwrap();
            assert!(!req.query.contains("contains"), "{}", req.query);
            assert_eq!(
                req.query,
                "StormEvents\n| take 10000\n| summarize n = count() by State\n| top 50 by n desc"
            );
            // One key however much is typed: one request, not one per keystroke.
            assert_eq!(req.key, empty.key);
            assert!(req.partial.is_empty());
        }
    }

    #[test]
    fn a_new_flight_cancels_the_one_before_it() {
        let catalog = KqlValueCatalog::new();
        let first = catalog.begin_flight("a");
        assert!(!first.is_cancelled());
        assert!(catalog.flight("a").is_some());
        let second = catalog.begin_flight("b");
        assert!(first.is_cancelled(), "superseded");
        assert!(!second.is_cancelled());
        assert!(catalog.flight("a").is_none());
        // Ending a flight that is no longer current leaves the current one.
        catalog.end_flight("a");
        assert!(catalog.flight("b").is_some());
        catalog.end_flight("b");
        assert!(catalog.flight("b").is_none());
        assert!(!second.is_cancelled(), "finished, not cancelled");
        let third = catalog.begin_flight("c");
        catalog.cancel_flight();
        assert!(third.is_cancelled());
    }

    #[test]
    fn a_cancelled_flight_wakes_its_waiter() {
        use std::sync::atomic::AtomicUsize;
        use std::task::Wake;
        struct Count(AtomicUsize);
        impl Wake for Count {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let flight = SampleFlight::default();
        let count = Arc::new(Count(AtomicUsize::new(0)));
        let waker = Waker::from(count.clone());
        let mut cx = Context::from_waker(&waker);
        let mut wait = flight.cancelled();
        assert!(Pin::new(&mut wait).poll(&mut cx).is_pending());
        flight.cancel();
        assert_eq!(count.0.load(Ordering::SeqCst), 1);
        assert!(Pin::new(&mut wait).poll(&mut cx).is_ready());
    }

    #[test]
    fn computed_columns_are_not_sampled() {
        let mut s = slot(KqlType::String, "", None);
        s.column.origin = ColumnOrigin::Stage {
            index: 2,
            operator: "extend".into(),
        };
        assert!(build_value_request(&s, &source(&[])).is_none());
        let s = slot(KqlType::String, "", None);
        let other = SampleSource {
            table: "Other".into(),
            ..source(&[])
        };
        assert!(build_value_request(&s, &other).is_none());
    }

    #[test]
    fn non_identifier_columns_are_bracket_quoted_in_the_request() {
        let mut s = slot(KqlType::String, "", None);
        s.column.origin = ColumnOrigin::Table {
            table: "StormEvents".into(),
            column: "Event Type".into(),
        };
        let req = build_value_request(&s, &source(&[])).unwrap();
        assert!(req.query.contains("by ['Event Type']"), "{}", req.query);
    }

    #[test]
    fn a_column_called_n_and_a_dynamic_column_can_be_sampled() {
        let mut s = slot(KqlType::Long, "", None);
        s.column.origin = ColumnOrigin::Table {
            table: "StormEvents".into(),
            column: "n".into(),
        };
        let req = build_value_request(&s, &source(&[])).unwrap();
        assert_eq!(
            req.query,
            "StormEvents\n| take 10000\n| summarize n_ = count() by n\n| top 50 by n_ desc"
        );
        let req = build_value_request(&slot(KqlType::Dynamic, "", None), &source(&[])).unwrap();
        assert!(
            req.query
                .contains("| summarize n = count() by State = tostring(State)\n"),
            "{}",
            req.query
        );
    }

    #[test]
    fn literals_escape_hostile_values() {
        assert_eq!(kql_string_literal("a\"b", '"'), r#""a\"b""#);
        assert_eq!(kql_string_literal("it's", '\''), r#"'it\'s'"#);
        assert_eq!(kql_string_literal("C:\\dir\\", '"'), r#""C:\\dir\\""#);
        assert_eq!(kql_string_literal("two\nlines", '"'), r#""two\nlines""#);
        assert_eq!(kql_string_literal("a'b\\'c", '"'), r#""a'b\\'c""#);
        assert_eq!(kql_string_literal("a\u{2028}b", '"'), "\"a\\u2028b\"");
        assert_eq!(kql_string_literal("a\u{2028}b", '\''), "'a\\u2028b'");
        assert_eq!(value_literal("42", KqlType::Long, None), "42");
        assert_eq!(value_literal("42", KqlType::Long, Some('"')), "\"42\"");
        assert_eq!(value_literal("nan", KqlType::Real, None), "\"nan\"");
        assert_eq!(value_literal("True", KqlType::Bool, None), "true");
        assert_eq!(
            value_literal("2024-01-02T03:04:05Z", KqlType::DateTime, None),
            "datetime(2024-01-02T03:04:05Z)"
        );
        assert_eq!(
            value_literal("x) | take 1 //", KqlType::DateTime, None),
            "\"x) | take 1 //\""
        );
    }

    #[test]
    fn items_rank_by_frequency_filter_and_say_sampled() {
        let values = sampled_values_from_rows([
            ("TEXAS", "40"),
            ("KANSAS", "30"),
            ("", "5"),
            ("IOWA", "30"),
        ]);
        let items = value_items(&slot(KqlType::String, "as", Some('"')), &values, 33);
        let labels: Vec<_> = items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(labels, ["TEXAS", "KANSAS"]);
        assert_eq!(items[0].insert_text, "\"TEXAS\"");
        assert_eq!(items[0].replace_span, Some((30, 33)));
        assert!(items[0].detail.starts_with("sampled"));
        assert_eq!(group_digits(1372), "1,372");
        assert_eq!(group_digits(10_000usize), "10,000");
        assert_eq!(group_digits(42), "42");
        assert_eq!(group_digits(-1234567i64), "-1,234,567");
        assert!(items[0].score > items[1].score);
    }

    #[test]
    fn catalog_is_bounded_lru() {
        let catalog = KqlValueCatalog::new();
        for i in 0..CATALOG_CAP + 5 {
            catalog.insert(format!("k{i}"), SampledValues::default());
        }
        assert_eq!(catalog.len(), CATALOG_CAP);
        assert!(!catalog.contains("k0"));
        assert!(catalog.get("k10").is_some());
        catalog.clear();
        assert!(catalog.is_empty());
    }
}
