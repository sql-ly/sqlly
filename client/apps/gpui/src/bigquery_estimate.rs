//! The bytes a BigQuery run is expected to scan, shown beside Run.
//!
//! The figure comes from a dry run, which BigQuery does not bill. This module
//! decides when one is worth asking for, drops answers that arrive after the
//! text moved on, and words the result. Sending it belongs to the
//! [`DryRunEstimator`] the host is given.

use std::hash::{Hash, Hasher};

use futures::future::BoxFuture;
use sqlly_core::warehouse::{BigQuerySettings, WarehouseSettings};
use sqlly_core::{ConnectionProfile, DatabaseType, DisplayMessage};

use crate::results::format_compact_bytes;

/// Quiet time after the last edit before a dry run is sent.
pub const DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(500);

const TIB: f64 = 1024.0 * 1024.0 * 1024.0 * 1024.0;

/// What BigQuery says about how exact the figure is
/// (`totalBytesProcessedAccuracy`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum EstimateAccuracy {
    /// Not said, or a word this build does not know.
    #[default]
    Unknown,
    Precise,
    LowerBound,
    UpperBound,
}

#[cfg(test)]
impl EstimateAccuracy {
    pub fn from_api(word: &str) -> Self {
        match word {
            "PRECISE" => Self::Precise,
            "LOWER_BOUND" => Self::LowerBound,
            "UPPER_BOUND" => Self::UpperBound,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DryRunEstimate {
    /// `None` when the answer carried no figure.
    pub bytes: Option<u64>,
    pub accuracy: EstimateAccuracy,
}

/// A dry-run failure, optionally pinpointing `[line:column]` in the SQL.
#[derive(Debug, Clone, PartialEq)]
pub struct EstimateError {
    pub message: DisplayMessage,
    /// 1-based `(line, column)` reported by BigQuery, when present.
    pub position: Option<(u32, u32)>,
}

impl EstimateError {
    pub fn new(message: DisplayMessage) -> Self {
        Self {
            message,
            position: None,
        }
    }

    pub fn with_position(message: DisplayMessage, position: Option<(u32, u32)>) -> Self {
        Self { message, position }
    }
}

impl From<DisplayMessage> for EstimateError {
    fn from(message: DisplayMessage) -> Self {
        Self::new(message)
    }
}

/// Map a 1-based `(line, col)` from a BigQuery dry-run error into a byte range
/// `(start, end)` inside `sql`, expanding across the identifier/token at that
/// column so the editor's error underline is clearly visible.
pub fn dry_run_error_span(sql: &str, line_1based: u32, col_1based: u32) -> Option<(usize, usize)> {
    if line_1based == 0 || sql.is_empty() {
        return None;
    }
    let target_line = (line_1based - 1) as usize;
    let mut line_start = 0usize;
    for (idx, segment) in sql.split_inclusive('\n').enumerate() {
        if idx == target_line {
            let line_body = segment.trim_end_matches(['\r', '\n']);
            let col_chars = col_1based.saturating_sub(1) as usize;
            let rel_start = line_body
                .char_indices()
                .nth(col_chars)
                .map(|(byte_idx, _)| byte_idx)
                .unwrap_or(line_body.len());
            let tail = &line_body[rel_start..];
            let token_len = tail
                .char_indices()
                .take_while(|(_, ch)| ch.is_alphanumeric() || matches!(ch, '_' | '.' | '`'))
                .last()
                .map(|(i, ch)| i + ch.len_utf8())
                .filter(|len| *len > 0)
                .or_else(|| tail.chars().next().map(char::len_utf8))
                .unwrap_or(0);
            let start = line_start + rel_start;
            let end = (start + token_len).min(sql.len());
            return Some((start, end.max(start)));
        }
        line_start += segment.len();
    }
    None
}

pub type EstimateOutcome = Result<DryRunEstimate, EstimateError>;

/// Sends one `dryRun` job. It must never start a real one, open a sign-in, or
/// report a problem anywhere but in its result.
pub trait DryRunEstimator: Send + Sync {
    fn estimate(
        &self,
        profile: ConnectionProfile,
        sql: String,
    ) -> BoxFuture<'static, EstimateOutcome>;
}

fn settings(profile: &ConnectionProfile) -> Option<&BigQuerySettings> {
    match &profile.warehouse {
        Some(WarehouseSettings::BigQuery(settings))
            if profile.database_type == DatabaseType::BigQuery =>
        {
            Some(settings)
        }
        _ => None,
    }
}

/// Whether this is a connection an estimate could be made for.
pub fn is_bigquery(profile: &ConnectionProfile) -> bool {
    settings(profile).is_some()
}

/// Whether an estimate may be asked for on this connection at all: BigQuery,
/// already signed in. An estimate never triggers a sign-in.
pub fn can_estimate(profile: &ConnectionProfile) -> bool {
    settings(profile).is_some() && profile.runtime_cloud_iam_token.is_some()
}

/// Identifies what an estimate is for. `text` stands for the SQL that Run
/// would send; the settings are part of it because they change the answer.
pub fn estimate_key(profile: &ConnectionProfile, text: impl Hash) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    profile.id.0.hash(&mut hasher);
    profile.database.hash(&mut hasher);
    if let Some(settings) = settings(profile) {
        settings.billing_project.hash(&mut hasher);
        settings.default_dataset.hash(&mut hasher);
        settings.location.hash(&mut hasher);
    }
    hasher.finish()
}

#[derive(Debug, Clone, Default, PartialEq)]
enum Status {
    #[default]
    Nothing,
    Waiting,
    Ready(DryRunEstimate),
    Failed(EstimateError),
}

/// The estimate on screen and the question it answers.
#[derive(Debug, Default)]
pub struct EstimateState {
    key: Option<u64>,
    generation: u64,
    status: Status,
}

impl EstimateState {
    /// Follow the editor. `Some(generation)` means a debounced dry run should
    /// start; `None` means nothing changed, or there is nothing to estimate.
    pub fn retarget(&mut self, key: Option<u64>) -> Option<u64> {
        if key == self.key {
            return None;
        }
        self.key = key;
        self.generation += 1;
        self.status = if key.is_some() {
            Status::Waiting
        } else {
            Status::Nothing
        };
        key.map(|_| self.generation)
    }

    pub fn is_current(&self, generation: u64) -> bool {
        self.generation == generation
    }

    /// Show nothing for this text, e.g. when a parameter has no value yet.
    pub fn skip(&mut self, generation: u64) {
        if self.is_current(generation) {
            self.status = Status::Nothing;
        }
    }

    /// Take an answer. One for text that has since changed is dropped, and
    /// `false` says so.
    pub fn accept(&mut self, generation: u64, answer: EstimateOutcome) -> bool {
        if !self.is_current(generation) {
            return false;
        }
        self.status = match answer {
            Ok(estimate) => Status::Ready(estimate),
            Err(error) => Status::Failed(error),
        };
        true
    }

    /// What to show beside Run; `None` shows nothing.
    pub fn view(&self, profile: &ConnectionProfile) -> Option<EstimateView> {
        let settings = settings(profile)?;
        match &self.status {
            Status::Nothing => None,
            Status::Waiting => Some(EstimateView {
                label: crate::localization::text("warehouse.estimate.checking"),
                detail: cap_text(settings),
                over_cap: false,
            }),
            Status::Failed(error) => {
                let text = crate::localization::message(error.message.clone());
                let detail = match error.position {
                    Some((line, col)) => {
                        let tag = format!("[{line}:{col}]");
                        if text.contains(&tag) {
                            text
                        } else {
                            format!("{tag} {text}")
                        }
                    }
                    None => text,
                };
                Some(no_estimate(detail))
            }
            Status::Ready(estimate) => Some(estimate_view(*estimate, settings)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EstimateView {
    pub label: String,
    /// The tooltip.
    pub detail: String,
    pub over_cap: bool,
}

fn cap_text(settings: &BigQuerySettings) -> String {
    match settings.maximum_bytes_billed {
        Some(cap) => crate::localization::format(
            "warehouse.estimate.cap",
            &[("cap", &format_compact_bytes(cap))],
        ),
        None => crate::localization::text("warehouse.estimate.no_cap"),
    }
}

/// Dollars for `bytes` at the price the user typed. `None` without a price,
/// or for an amount too small to show as money.
fn price(bytes: u64, cents_per_tib: Option<u32>) -> Option<String> {
    let dollars = bytes as f64 / TIB * f64::from(cents_per_tib?) / 100.0;
    (dollars >= 0.005).then(|| format!("${dollars:.2}"))
}

fn no_estimate(detail: String) -> EstimateView {
    EstimateView {
        label: crate::localization::text("warehouse.estimate.unavailable"),
        detail,
        over_cap: false,
    }
}

fn estimate_view(estimate: DryRunEstimate, settings: &BigQuerySettings) -> EstimateView {
    let Some(bytes) = estimate.bytes else {
        return no_estimate(crate::localization::text("warehouse.estimate.no_figure"));
    };
    let over_cap = settings.maximum_bytes_billed.is_some_and(|cap| bytes > cap);
    let size = format_compact_bytes(bytes);
    let args = [("bytes", size.as_str())];
    let mut label = match estimate.accuracy {
        EstimateAccuracy::Precise | EstimateAccuracy::Unknown => {
            crate::localization::format("warehouse.estimate.figure", &args)
        }
        EstimateAccuracy::LowerBound => {
            crate::localization::format("warehouse.estimate.at_least", &args)
        }
        EstimateAccuracy::UpperBound => {
            crate::localization::format("warehouse.estimate.at_most", &args)
        }
    };
    if let Some(price) = price(bytes, settings.cents_per_tib) {
        label = format!("{label} (~{price})");
    }
    label = format!("{label} · {}", cap_text(settings));
    let detail = crate::localization::text(if over_cap {
        "warehouse.estimate.over_cap"
    } else if bytes == 0 {
        "warehouse.estimate.zero"
    } else {
        "warehouse.estimate.explanation"
    });
    EstimateView {
        label,
        detail,
        over_cap,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::{SecretProvider, SecretRef};
    use std::sync::Mutex;

    const GIB: u64 = 1024 * 1024 * 1024;

    fn profile(engine: DatabaseType, token: bool) -> ConnectionProfile {
        let mut profile = ConnectionProfile::sql_login(
            "p",
            "bigquery.googleapis.com",
            "",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: String::new(),
            },
        );
        profile.database_type = engine;
        profile.warehouse = WarehouseSettings::default_for(engine);
        profile.runtime_cloud_iam_token = token.then(|| "token".to_string());
        profile
    }

    fn estimate(bytes: u64) -> DryRunEstimate {
        DryRunEstimate {
            bytes: Some(bytes),
            accuracy: EstimateAccuracy::Precise,
        }
    }

    #[derive(Default)]
    struct Fake(Mutex<Vec<String>>);

    impl DryRunEstimator for Fake {
        fn estimate(
            &self,
            _: ConnectionProfile,
            sql: String,
        ) -> BoxFuture<'static, EstimateOutcome> {
            let bytes = sql.len() as u64;
            self.0.lock().unwrap().push(sql);
            Box::pin(async move { Ok(estimate(bytes)) })
        }
    }

    /// The host's steps without a window: follow the text, then ask.
    fn ask(state: &mut EstimateState, fake: &Fake, p: &ConnectionProfile, sql: &str) {
        let key = can_estimate(p).then(|| estimate_key(p, sql));
        if let Some(generation) = state.retarget(key) {
            let answer = futures::executor::block_on(fake.estimate(p.clone(), sql.to_string()));
            state.accept(generation, answer);
        }
    }

    #[test]
    fn nothing_is_sent_for_other_engines_or_before_sign_in() {
        let fake = Fake::default();
        let mut state = EstimateState::default();
        for p in [
            profile(DatabaseType::Postgres, true),
            profile(DatabaseType::Snowflake, true),
            profile(DatabaseType::Databricks, true),
            profile(DatabaseType::BigQuery, false),
        ] {
            ask(&mut state, &fake, &p, "SELECT 1");
            assert_eq!(state.view(&p), None, "{:?}", p.database_type);
        }
        assert!(fake.0.lock().unwrap().is_empty());
    }

    #[test]
    fn the_same_text_is_asked_once() {
        let fake = Fake::default();
        let mut state = EstimateState::default();
        let p = profile(DatabaseType::BigQuery, true);
        ask(&mut state, &fake, &p, "SELECT 1");
        ask(&mut state, &fake, &p, "SELECT 1");
        ask(&mut state, &fake, &p, "SELECT 2");
        assert_eq!(*fake.0.lock().unwrap(), ["SELECT 1", "SELECT 2"]);
    }

    #[test]
    fn a_changed_location_asks_again() {
        let p = profile(DatabaseType::BigQuery, true);
        let mut moved = p.clone();
        if let Some(WarehouseSettings::BigQuery(settings)) = moved.warehouse.as_mut() {
            settings.location = Some("EU".into());
        }
        assert_ne!(estimate_key(&p, "x"), estimate_key(&moved, "x"));
    }

    #[test]
    fn an_answer_for_older_text_is_dropped() {
        let p = profile(DatabaseType::BigQuery, true);
        let mut state = EstimateState::default();
        let old = state.retarget(Some(1)).unwrap();
        let new = state.retarget(Some(2)).unwrap();
        assert!(!state.accept(old, Ok(estimate(5 * GIB))));
        assert!(!state.view(&p).unwrap().label.contains("5.00 GiB"));
        assert!(state.accept(new, Ok(estimate(7 * GIB))));
        assert!(state.view(&p).unwrap().label.contains("7.00 GiB"));
        state.retarget(None);
        assert_eq!(state.view(&p), None, "a disconnect clears the figure");
    }

    #[test]
    fn a_figure_over_the_cap_is_marked() {
        let settings = BigQuerySettings::default();
        assert!(!estimate_view(estimate(100 * GIB), &settings).over_cap);
        assert!(estimate_view(estimate(100 * GIB + 1), &settings).over_cap);
        let uncapped = BigQuerySettings {
            maximum_bytes_billed: None,
            ..Default::default()
        };
        assert!(!estimate_view(estimate(u64::MAX), &uncapped).over_cap);
    }

    #[test]
    fn money_appears_only_with_a_price_the_user_typed() {
        assert_eq!(price(1024 * GIB, None), None);
        assert_eq!(price(1024 * GIB, Some(625)).as_deref(), Some("$6.25"));
        assert_eq!(price(512 * GIB, Some(625)).as_deref(), Some("$3.12"));
        assert_eq!(price(1, Some(625)), None, "never shown as $0.00");
    }

    #[test]
    fn an_answer_without_a_figure_is_not_zero() {
        let view = estimate_view(
            DryRunEstimate {
                bytes: None,
                accuracy: EstimateAccuracy::Unknown,
            },
            &BigQuerySettings::default(),
        );
        assert!(!view.label.contains("0 B"));
    }

    #[test]
    fn unknown_accuracy_words_claim_nothing() {
        assert_eq!(
            EstimateAccuracy::from_api("UPPER_BOUND"),
            EstimateAccuracy::UpperBound
        );
        for word in ["", "UNKNOWN", "SOMETHING_NEW"] {
            assert_eq!(EstimateAccuracy::from_api(word), EstimateAccuracy::Unknown);
        }
    }

    #[test]
    fn dry_run_error_includes_line_and_column_in_detail() {
        let p = profile(DatabaseType::BigQuery, true);
        let mut state = EstimateState::default();
        let generation = state.retarget(Some(1)).unwrap();
        state.accept(
            generation,
            Err(EstimateError::with_position(
                DisplayMessage::raw("Unrecognized name: x"),
                Some((4, 9)),
            )),
        );
        let view = state.view(&p).unwrap();
        assert_eq!(view.detail, "[4:9] Unrecognized name: x");

        let generation = state.retarget(Some(2)).unwrap();
        state.accept(
            generation,
            Err(EstimateError::with_position(
                DisplayMessage::raw("Syntax error at [4:9]"),
                Some((4, 9)),
            )),
        );
        assert_eq!(state.view(&p).unwrap().detail, "Syntax error at [4:9]");
    }

    #[test]
    fn dry_run_error_span_maps_line_col_to_token_bytes() {
        let sql = "SELECT\n  bad_col\nFROM t";
        let (start, end) = dry_run_error_span(sql, 2, 3).expect("span on line 2 col 3");
        assert_eq!(&sql[start..end], "bad_col");
        assert_eq!(dry_run_error_span(sql, 0, 1), None);
        assert_eq!(dry_run_error_span(sql, 99, 1), None);
    }
}
