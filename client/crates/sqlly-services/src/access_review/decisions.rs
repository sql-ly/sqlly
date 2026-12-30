//! Reviewer decisions: an append-only, hash-chained log, and a spreadsheet for reviewers who do
//! not use SQLly.

use std::collections::BTreeMap;

use sqlly_core::formula_guard::guard_text;

use super::model::*;
use super::notice::Notice;
use super::sheet_text::{decode, one_line, same_after_spreadsheet, separator};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecisionError {
    NoReviewer,
    NothingSelected,
    UnknownItem { key: String },
}

impl std::fmt::Display for DecisionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoReviewer => write!(f, "enter the reviewer's name"),
            Self::NothingSelected => write!(f, "no access was selected"),
            Self::UnknownItem { key } => write!(f, "this review has no item {key}"),
        }
    }
}

impl std::error::Error for DecisionError {}

fn record_hash(r: &DecisionRecord) -> String {
    let fields = serde_json::json!([
        r.sequence,
        r.items,
        r.decision,
        r.reviewer,
        r.note,
        r.decided_at_utc,
        r.previous_hash,
    ]);
    sha256_hex(fields.to_string().as_bytes())
}

/// Appends one decision covering `keys`. Changing a decision appends another record; the earlier
/// one stays in the log.
pub fn record_decision(
    review: &mut AccessReview,
    keys: &[String],
    decision: Decision,
    reviewer: &str,
    note: &str,
    decided_at_utc: &str,
) -> Result<(), DecisionError> {
    let reviewer = reviewer.trim();
    if reviewer.is_empty() {
        return Err(DecisionError::NoReviewer);
    }
    if keys.is_empty() {
        return Err(DecisionError::NothingSelected);
    }
    let known: std::collections::BTreeSet<&str> =
        review.items.iter().map(|i| i.key.as_str()).collect();
    if let Some(key) = keys.iter().find(|k| !known.contains(k.as_str())) {
        return Err(DecisionError::UnknownItem { key: key.clone() });
    }
    let mut items = keys.to_vec();
    items.sort();
    items.dedup();
    let record = DecisionRecord {
        sequence: 0,
        items,
        decision,
        reviewer: reviewer.to_string(),
        note: note.trim().to_string(),
        decided_at_utc: decided_at_utc.to_string(),
        previous_hash: String::new(),
        hash: String::new(),
    };
    append_decision(review, record);
    Ok(())
}

/// Puts the record at the end of the log and ties it to the one before.
pub(super) fn append_decision(review: &mut AccessReview, mut record: DecisionRecord) {
    record.sequence = review.decisions.len() as u64 + 1;
    // The first record is tied to what was collected, so a log cannot be moved to another review.
    record.previous_hash =
        (review.decisions.last()).map_or_else(|| review.content_sha256.clone(), |r| r.hash.clone());
    record.hash = record_hash(&record);
    review.decisions.push(record);
}

/// Whether the log is unbroken and belongs to this review. It cannot tell that records are missing
/// from the end; the manifest of an evidence folder holds the length and the last hash for that.
pub fn verify_decision_log(review: &AccessReview) -> bool {
    let mut previous = review.content_sha256.as_str();
    review.decisions.iter().enumerate().all(|(n, r)| {
        let good =
            r.sequence == n as u64 + 1 && r.hash == record_hash(r) && r.previous_hash == previous;
        previous = &r.hash;
        good
    })
}

/// The latest decision for each item.
pub fn current_decisions(review: &AccessReview) -> BTreeMap<String, &DecisionRecord> {
    let mut out = BTreeMap::new();
    for record in &review.decisions {
        for key in &record.items {
            out.insert(key.clone(), record);
        }
    }
    out
}

pub(super) fn csv_text(rows: impl IntoIterator<Item = Vec<String>>) -> String {
    let mut writer = csv::WriterBuilder::new()
        .terminator(csv::Terminator::CRLF)
        .from_writer(Vec::new());
    for row in rows {
        // Names come from the server; a spreadsheet must not run one as a formula.
        let cells: Vec<String> = row.iter().map(|c| guard_text(c).into_owned()).collect();
        // Writing to memory cannot fail, and every row of a table has the same width.
        let _ = writer.write_record(&cells);
    }
    String::from_utf8(writer.into_inner().unwrap_or_default()).unwrap_or_default()
}

/// What the last column of every table says when the review behind it is incomplete.
const ACCESS_MISSING: &str = "no: access may be missing";
pub(super) const COMPLETE: &str = "yes";

/// A table that says in every row whether the review behind it is complete, because a CSV is
/// copied and mailed without the report. Without rows, one that is blank otherwise says it when
/// there is more to say than yes.
pub(super) fn stated_csv(
    header: Vec<String>,
    rows: impl IntoIterator<Item = Vec<String>>,
    stated: &str,
) -> String {
    let with = |mut row: Vec<String>, last: &str| {
        row.push(last.to_string());
        row
    };
    let blank = vec![String::new(); header.len()];
    let mut rows: Vec<Vec<String>> = rows.into_iter().map(|r| with(r, stated)).collect();
    if stated != COMPLETE && rows.is_empty() {
        rows.push(with(blank, stated));
    }
    csv_text(std::iter::once(with(header, "review_complete")).chain(rows))
}

/// For the last column: whether the review is complete, and any other server accepted for it.
pub(super) fn completeness(review: &AccessReview) -> String {
    let complete = if review.is_incomplete() {
        ACCESS_MISSING
    } else {
        COMPLETE
    };
    let accepted = review.accepted_servers().map(|(s, a)| a.of_server(s));
    stated(complete, accepted)
}

pub(super) fn stated(complete: &str, accepted: impl Iterator<Item = Notice>) -> String {
    let accepted = accepted.map(|n| format!(". {n}"));
    std::iter::once(complete.to_string())
        .chain(accepted)
        .collect()
}

const SHEET_COLUMNS: [&str; 16] = [
    "review_id",
    "key",
    "decision_state",
    "server",
    "database",
    "principal",
    "type",
    "access",
    "elevated",
    "flags",
    "people",
    "last_time",
    "decision",
    "reviewer",
    "note",
    "decided_at",
];

/// One row per item, with the decision columns to fill in: keep, revoke or follow_up.
pub fn decision_sheet_csv(review: &AccessReview, baseline: Option<&AccessReview>) -> String {
    let now = current_decisions(review);
    let last = baseline.map(current_decisions).unwrap_or_default();
    let header = SHEET_COLUMNS.iter().map(|c| (*c).to_string()).collect();
    let rows = review.items.iter().map(|i| {
        let decision = now.get(&i.key);
        vec![
            review.id.clone(),
            i.key.clone(),
            decision_state(decision.copied()),
            i.server.clone(),
            i.database.clone().unwrap_or_default(),
            i.principal.clone(),
            i.kind.code().to_string(),
            i.describe(),
            if i.denied { "" } else { i.elevation.code() }.to_string(),
            flags_text(i),
            people_text(review, i),
            last.get(&i.key)
                .map(|d| format!("{} by {}", d.decision.code(), d.reviewer))
                .unwrap_or_default(),
            decision
                .map(|d| d.decision.code().to_string())
                .unwrap_or_default(),
            decision.map(|d| d.reviewer.clone()).unwrap_or_default(),
            decision.map(|d| d.note.clone()).unwrap_or_default(),
            decision
                .map(|d| d.decided_at_utc.clone())
                .unwrap_or_default(),
        ]
    });
    // Without the mark at the start, Excel reads the file in the regional code page.
    format!(
        "\u{feff}{}",
        stated_csv(header, rows, &completeness(review))
    )
}

/// Names the decision a row was exported with, so a sheet cannot undo what was decided since.
fn decision_state(record: Option<&DecisionRecord>) -> String {
    match record {
        // The letter keeps a spreadsheet from reading it as a number.
        Some(r) => format!("d{}", r.hash.get(..16).unwrap_or(&r.hash)),
        None => "none".to_string(),
    }
}

pub(super) fn flags_text(item: &AccessItem) -> String {
    let flags: Vec<&str> = item.flags.iter().map(|f| f.code()).collect();
    flags.join(" ")
}

/// How many people a directory group stands for, or that nobody knows.
pub(super) fn people_text(review: &AccessReview, item: &AccessItem) -> String {
    if !item.has_flag(AccountFlag::DirectoryGroup) {
        return String::new();
    }
    match review.group(&item.server, &item.principal) {
        Some(g) if g.status == GroupStatus::Expanded => g.people().count().to_string(),
        Some(g) if matches!(g.status, GroupStatus::Unverified | GroupStatus::Partial) => {
            format!("at least {}", g.people().count())
        }
        _ => "not known".to_string(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SheetError {
    Unreadable {
        detail: String,
    },
    MissingColumn {
        name: String,
    },
    /// Every problem found, one line each. Nothing was applied.
    Rows {
        problems: Vec<String>,
    },
}

impl std::fmt::Display for SheetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreadable { detail } => write!(f, "nothing was imported: {detail}"),
            Self::MissingColumn { name } => write!(
                f,
                "nothing was imported: the spreadsheet has no {name} column. Export the spreadsheet again and fill in only the decision, reviewer and note columns"
            ),
            Self::Rows { problems } => write!(
                f,
                "nothing was imported; fix these rows first:\n{}",
                problems.join("\n")
            ),
        }
    }
}

impl std::error::Error for SheetError {}

/// A decision already on record whose reviewer or note came back changed in a way a spreadsheet
/// changes cells by itself, such as `00123` to `123`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteQuestion {
    pub principal: String,
    pub access: String,
    /// Reviewer and note on record, which stay unless the person says otherwise.
    pub recorded: (String, String),
    pub in_sheet: (String, String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SheetImport {
    /// How many items got a new decision.
    pub applied: usize,
    /// Differences left out because the spreadsheet program probably made them.
    pub questions: Vec<NoteQuestion>,
}

/// Applies a filled-in sheet, all or nothing. Rows without a decision, and rows that repeat the
/// decision already on record, change nothing. A row that was decided again since the export, or
/// whose server, database, account or access does not match its key, stops the import. What a
/// spreadsheet program does to a file it saves is allowed for; `take_changed_notes` records
/// reviewers and notes that differ only that way instead of asking about them.
pub fn apply_decision_sheet(
    review: &mut AccessReview,
    bytes: &[u8],
    default_reviewer: &str,
    take_changed_notes: bool,
    imported_at_utc: &str,
) -> Result<SheetImport, SheetError> {
    let sheet = decode(bytes).map_err(|detail| SheetError::Unreadable { detail })?;
    let (delimiter, text) = separator(&sheet.text);
    let mut reader = csv::ReaderBuilder::new()
        .flexible(true)
        .delimiter(delimiter)
        .from_reader(text.as_bytes());
    let headers = reader
        .headers()
        .map_err(|e| SheetError::Unreadable {
            detail: format!("{e}. Save the spreadsheet as CSV UTF-8 and try again"),
        })?
        .clone();
    let column = |name: &str| {
        headers
            .iter()
            .position(|h| h.trim().eq_ignore_ascii_case(name))
    };
    let need = |name: &str| {
        column(name).ok_or_else(|| SheetError::MissingColumn {
            name: name.to_string(),
        })
    };
    let (id_col, key_col, decision_col) = (need("review_id")?, need("key")?, need("decision")?);
    let state_col = need("decision_state")?;
    const DESCRIBED: [&str; 5] = ["server", "database", "principal", "type", "access"];
    let mut described = Vec::new();
    for name in DESCRIBED {
        described.push(need(name)?);
    }
    let (reviewer_col, note_col) = (column("reviewer"), column("note"));

    let on_record: BTreeMap<String, (Decision, String, String)> = current_decisions(review)
        .into_iter()
        .map(|(k, r)| (k, (r.decision, r.reviewer.clone(), r.note.clone())))
        .collect();
    let states: BTreeMap<String, String> = current_decisions(review)
        .into_iter()
        .map(|(k, r)| (k, decision_state(Some(r))))
        .collect();
    let mut problems = Vec::new();
    let mut questions = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    // Rows that say the same thing become one record, as a bulk decision in the app would.
    let mut batches: BTreeMap<(Decision, String, String), Vec<String>> = BTreeMap::new();
    for (n, record) in reader.records().enumerate() {
        let line = n + 2;
        let record = match record {
            Ok(r) => r,
            Err(e) => {
                problems.push(format!(
                    "line {line}: {e}; save the spreadsheet as CSV UTF-8 and try again"
                ));
                continue;
            }
        };
        let get = |c: usize| unguard(record.get(c).unwrap_or("").trim());
        let raw = get(decision_col);
        if raw.is_empty() {
            continue;
        }
        let key = get(key_col).to_string();
        if get(id_col) != review.id {
            problems.push(format!(
                "line {line}: this row belongs to a different review; import it into the review it was exported from"
            ));
            continue;
        }
        let Some(item) = review.item(&key) else {
            problems.push(format!(
                "line {line}: no item {key} in this review; the key column was changed, so export the spreadsheet again"
            ));
            continue;
        };
        let cells = described.iter().map(|c| record.get(*c).unwrap_or(""));
        let cells: Vec<&str> = cells.collect();
        // Sorting some of the columns would put a decision on somebody else's row.
        if let Some(n) = differing_cell(item, &cells, sheet.lossy) {
            problems.push(format!(
                "line {line}: the {} column says \"{}\", which does not belong to item {key} ({}); the rows may have been mixed up, so export the spreadsheet again and sort whole rows only",
                DESCRIBED[n], cells[n], item.principal
            ));
            continue;
        }
        let exact = identity_cells(item)
            .iter()
            .zip(&cells)
            .all(|(want, cell)| is_exact(want, cell));
        if !exact
            && let Some(twin) = review
                .items
                .iter()
                .find(|i| i.key != key && differing_cell(i, &cells, sheet.lossy).is_none())
        {
            problems.push(format!(
                "line {line}: the spreadsheet program changed this row, and it now fits both {} and {} ({}); decide this one in SQLly, or export again and save as CSV UTF-8 without opening it in Excel",
                item.principal, twin.principal, item.describe()
            ));
            continue;
        }
        if !seen.insert(key.clone()) {
            problems.push(format!(
                "line {line}: item {key} appears twice; delete one of the two rows"
            ));
            continue;
        }
        let Some(decision) = Decision::parse(raw) else {
            problems.push(format!(
                "line {line}: decision must be keep, revoke or follow_up, not {raw}"
            ));
            continue;
        };
        let mut reviewer = match reviewer_col.map(get).unwrap_or("") {
            "" => default_reviewer.trim(),
            name => name,
        }
        .to_string();
        if reviewer.is_empty() {
            problems.push(format!(
                "line {line}: the reviewer is missing; fill in the reviewer column"
            ));
            continue;
        }
        let mut note = note_col.map(get).unwrap_or("").to_string();
        let old = on_record.get(&key);
        if old == Some(&(decision, reviewer.clone(), note.clone())) {
            continue;
        }
        if let Some((was, by, about)) = old
            && !take_changed_notes
        {
            let same_reviewer = same_after_spreadsheet(by, &reviewer, sheet.lossy);
            let same_note = same_after_spreadsheet(about, &note, sheet.lossy);
            if *was == decision && same_reviewer && same_note {
                // Line ends and spaces are not worth a question.
                if one_line(by) != one_line(&reviewer) || one_line(about) != one_line(&note) {
                    questions.push(NoteQuestion {
                        principal: item.principal.clone(),
                        access: item.describe(),
                        recorded: (by.clone(), about.clone()),
                        in_sheet: (reviewer, note),
                    });
                }
                continue;
            }
            // Something else changed; keep what the reviewer once typed where only Excel touched it.
            if same_reviewer {
                reviewer.clone_from(by);
            }
            if same_note {
                note.clone_from(about);
            }
        }
        let now = states.get(&key).map_or("none", String::as_str);
        if get(state_col) != now {
            problems.push(format!(
                "line {line}: {} ({}) was decided again after this spreadsheet was exported; export it again",
                item.principal,
                item.describe()
            ));
            continue;
        }
        batches
            .entry((decision, reviewer, note))
            .or_default()
            .push(key);
    }
    if !problems.is_empty() {
        return Err(SheetError::Rows { problems });
    }
    let mut applied = 0;
    for ((decision, reviewer, note), keys) in batches {
        applied += keys.len();
        record_decision(review, &keys, decision, &reviewer, &note, imported_at_utc).map_err(
            |e| SheetError::Rows {
                problems: vec![e.to_string()],
            },
        )?;
    }
    Ok(SheetImport { applied, questions })
}

/// What the sheet says of an item, in the order of its descriptive columns.
fn identity_cells(item: &AccessItem) -> [String; 5] {
    [
        item.server.clone(),
        item.database.clone().unwrap_or_default(),
        item.principal.clone(),
        item.kind.code().to_string(),
        item.describe(),
    ]
}

fn is_exact(want: &str, cell: &str) -> bool {
    let cell = one_line(cell);
    cell == one_line(want) || cell == one_line(&guard_text(want))
}

/// The first cell that cannot come from this item.
fn differing_cell(item: &AccessItem, cells: &[&str], lossy: bool) -> Option<usize> {
    identity_cells(item)
        .iter()
        .zip(cells)
        .position(|(want, cell)| {
            !is_exact(want, cell)
                && !same_after_spreadsheet(want, cell, lossy)
                && !same_after_spreadsheet(&guard_text(want), cell, lossy)
        })
}

/// Drops the apostrophe [`csv_text`] put in front of a formula-like value.
fn unguard(text: &str) -> &str {
    match text.strip_prefix('\'') {
        Some(rest) if guard_text(rest).as_ref() == text => rest,
        _ => text,
    }
}
