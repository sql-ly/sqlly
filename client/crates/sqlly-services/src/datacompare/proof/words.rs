//! What each part of a result means, in words. The app translates these; the
//! report files and the command line use the English text.

#[cfg(not(target_arch = "wasm32"))]
use sqlly_core::ConnectionRoute;
use sqlly_core::DisplayMessage;

#[cfg(not(target_arch = "wasm32"))]
use super::checkpoint::ResumeError;
use super::doubt::{Doubt, DoubtAbout};
use super::hints::Hint;
use super::plan::{LeftOutReason, PLAN_VERSION, PlanError};
#[cfg(not(target_arch = "wasm32"))]
use super::reader::Side;
use super::report::{
    Activity, ExampleKind, Incomplete, NotRun, Outcome, Report, SideName, StructureStatus,
    TableReport, Verdict,
};
use super::rules::{
    Conversion, Digits, Incomparable, LargeObjects, Rounding, Tolerances, UuidByteOrder,
};
use super::structure::{Finding, FindingKind};
#[cfg(not(target_arch = "wasm32"))]
use super::types::Dialect;

fn say(key: &'static str, template: &str, args: &[(&str, &str)]) -> DisplayMessage {
    let mut text = template.to_string();
    for (name, value) in args {
        text = text.replace(&format!("{{{name}}}"), value);
    }
    args.iter()
        .fold(DisplayMessage::new(key, text), |m, (name, value)| {
            m.with_arg(*name, *value)
        })
}

/// A warning to give before a check: Oracle's client ends the whole program,
/// and with it the report, when it finds no file left to open. Over a bridge or
/// relay it runs on another computer, whose limit is not known here.
#[cfg(not(target_arch = "wasm32"))]
pub fn few_files_warning(
    source: &Side,
    target: &Side,
    hard_limit: Option<u64>,
) -> Option<DisplayMessage> {
    let here = |side: &Side| {
        side.dialect == Dialect::Oracle && side.profile.route == ConnectionRoute::Direct
    };
    let limit = hard_limit.filter(|limit| *limit < 1_024)?;
    (here(source) || here(target)).then(|| {
        say(
            "services.migration_check.warning.few_files",
            "This system lets a program open only {count} files. If they run out during the check, Oracle's client can end SQLly, and there is no report. Raise the hard limit for open files to at least 1,024 first",
            &[("count", &grouped(limit))],
        )
    })
}

/// `1234567` as `1,234,567`.
pub fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

impl Verdict {
    pub fn message(self) -> DisplayMessage {
        match self {
            Self::Matched => say("services.migration_check.verdict.matched", "Matched", &[]),
            Self::Different => say(
                "services.migration_check.verdict.different",
                "Different",
                &[],
            ),
            Self::NotComparable => say(
                "services.migration_check.verdict.not_comparable",
                "Not comparable",
                &[],
            ),
            Self::NotChecked => say(
                "services.migration_check.verdict.not_checked",
                "Not checked",
                &[],
            ),
        }
    }
}

impl Outcome {
    pub fn message(self) -> DisplayMessage {
        match self {
            Self::Matched => say(
                "services.migration_check.outcome.matched",
                "Everything in the plan matched",
                &[],
            ),
            Self::Different => say(
                "services.migration_check.outcome.different",
                "Differences were found",
                &[],
            ),
            Self::NotProven => say(
                "services.migration_check.outcome.not_proven",
                "No differences were found, but not everything could be proven",
                &[],
            ),
            Self::Cancelled => say(
                "services.migration_check.outcome.cancelled",
                "The check was stopped before it finished",
                &[],
            ),
        }
    }
}

impl ExampleKind {
    pub fn message(self) -> DisplayMessage {
        match self {
            Self::Missing => say(
                "services.migration_check.example.missing",
                "Missing from the target",
                &[],
            ),
            Self::Extra => say(
                "services.migration_check.example.extra",
                "Only on the target",
                &[],
            ),
            Self::Changed => say(
                "services.migration_check.example.changed",
                "Different values",
                &[],
            ),
            Self::RepeatedKey => say(
                "services.migration_check.example.repeated_key",
                "Key repeats, rows do not agree",
                &[],
            ),
        }
    }
}

impl Hint {
    pub fn message(self) -> DisplayMessage {
        match self {
            Self::EmptyAndNull => say(
                "services.migration_check.hint.empty_and_null",
                "empty text on one side, NULL on the other",
                &[],
            ),
            Self::TrailingSpaces => say(
                "services.migration_check.hint.trailing_spaces",
                "only trailing spaces differ",
                &[],
            ),
            Self::LetterCase => say(
                "services.migration_check.hint.letter_case",
                "only upper and lower case differ",
                &[],
            ),
            Self::LineEndings => say(
                "services.migration_check.hint.line_endings",
                "only line endings differ",
                &[],
            ),
            Self::CutShort => say(
                "services.migration_check.hint.cut_short",
                "one value is cut short",
                &[],
            ),
            Self::Rounded => say(
                "services.migration_check.hint.rounded",
                "one value is rounded",
                &[],
            ),
            Self::TimePrecision => say(
                "services.migration_check.hint.time_precision",
                "less than one second apart",
                &[],
            ),
            Self::TimeShift => say(
                "services.migration_check.hint.time_shift",
                "shifted like a time zone",
                &[],
            ),
        }
    }
}

impl Conversion {
    pub fn message(self) -> DisplayMessage {
        match self {
            Self::NumberAsBoolean => say(
                "services.migration_check.conversion.number_as_boolean",
                "true and false compared as 1 and 0",
                &[],
            ),
            Self::FloatAsDecimal => say(
                "services.migration_check.conversion.float_as_decimal",
                "floating point compared with exact decimal",
                &[],
            ),
            Self::RealWidened => say(
                "services.migration_check.conversion.real_widened",
                "single precision compared with double precision",
                &[],
            ),
            Self::UuidAsText => say(
                "services.migration_check.conversion.uuid_as_text",
                "UUID compared with its text",
                &[],
            ),
            Self::UuidAsBytes => say(
                "services.migration_check.conversion.uuid_as_bytes",
                "UUID compared with its bytes",
                &[],
            ),
            Self::DateAsTimestamp => say(
                "services.migration_check.conversion.date_as_timestamp",
                "date compared with midnight of that day",
                &[],
            ),
            Self::OffsetNotStored => say(
                "services.migration_check.conversion.offset_not_stored",
                "same moment compared; one side does not store the original offset",
                &[],
            ),
            Self::JsonByContent => say(
                "services.migration_check.conversion.json_by_content",
                "JSON compared by content, not spacing or key order",
                &[],
            ),
            Self::FixedPadding => say(
                "services.migration_check.conversion.fixed_padding",
                "padding of fixed-length text not compared",
                &[],
            ),
            Self::ServerText => say(
                "services.migration_check.conversion.server_text",
                "compared as the server's own text",
                &[],
            ),
            Self::Forced => say(
                "services.migration_check.conversion.forced",
                "compared the way the plan asks",
                &[],
            ),
        }
    }
}

impl Incomparable {
    pub fn message(self) -> DisplayMessage {
        match self {
            Self::Types => say(
                "services.migration_check.incomparable.types",
                "these types have no common meaning",
                &[],
            ),
            Self::TimeZoneNeeded => say(
                "services.migration_check.incomparable.time_zone_needed",
                "one side stores a time zone and the other does not; choose the time zone to assume",
                &[],
            ),
            Self::BooleanWordsNeeded => say(
                "services.migration_check.incomparable.boolean_words_needed",
                "one side stores text and the other true or false; choose the words that mean true and false",
                &[],
            ),
            Self::Xml => say(
                "services.migration_check.incomparable.xml",
                "servers rewrite XML when storing it, so its text cannot be compared",
                &[],
            ),
            Self::NoExactText => say(
                "services.migration_check.incomparable.no_exact_text",
                "the server gives no exact text of this type",
                &[],
            ),
        }
    }
}

impl LeftOutReason {
    pub fn message(self) -> DisplayMessage {
        match self {
            Self::Excluded => say(
                "services.migration_check.left_out.excluded",
                "Left out on purpose",
                &[],
            ),
            Self::NoPartner => say(
                "services.migration_check.left_out.no_partner",
                "No table with this name on the other side",
                &[],
            ),
            Self::Ambiguous => say(
                "services.migration_check.left_out.ambiguous",
                "More than one table could be the partner",
                &[],
            ),
            Self::Derived => say(
                "services.migration_check.left_out.derived",
                "A materialized view, made from other tables",
                &[],
            ),
            Self::NotPlain => say(
                "services.migration_check.left_out.not_plain",
                "Not an ordinary table (an object table, a foreign table or one that keeps its history), so its rows are not compared",
                &[],
            ),
        }
    }
}

impl NotRun {
    pub fn message(&self) -> DisplayMessage {
        match self {
            Self::LeftOut { why } => why.message(),
            Self::NotInPlan => say(
                "services.migration_check.not_run.not_in_plan",
                "In the database but not in the plan",
                &[],
            ),
            Self::TableMissing {
                side: SideName::Source,
            } => say(
                "services.migration_check.not_run.table_missing_source",
                "The source has no such table",
                &[],
            ),
            Self::TableMissing {
                side: SideName::Target,
            } => say(
                "services.migration_check.not_run.table_missing_target",
                "The target has no such table",
                &[],
            ),
            Self::ColumnMissing {
                side: SideName::Source,
                column,
            } => say(
                "services.migration_check.not_run.column_missing_source",
                "The source table has no column {column_name}",
                &[("column_name", column)],
            ),
            Self::ColumnMissing {
                side: SideName::Target,
                column,
            } => say(
                "services.migration_check.not_run.column_missing_target",
                "The target table has no column {column_name}",
                &[("column_name", column)],
            ),
            Self::SameTable => say(
                "services.migration_check.not_run.same_table",
                "Both connections lead to this same table, so comparing it would prove nothing",
                &[],
            ),
            Self::RowsHidden {
                side: SideName::Source,
            } => say(
                "services.migration_check.not_run.rows_hidden_source",
                "The source hides rows from this login with a row security policy",
                &[],
            ),
            Self::RowsHidden {
                side: SideName::Target,
            } => say(
                "services.migration_check.not_run.rows_hidden_target",
                "The target hides rows from this login with a row security policy",
                &[],
            ),
            Self::Cancelled => say(
                "services.migration_check.not_run.cancelled",
                "Stopped before it finished",
                &[],
            ),
            Self::Incomplete { what } => what.message(),
            Self::Failed { message } => say(
                "services.migration_check.not_run.failed",
                "Could not be read: {detail}",
                &[("detail", message)],
            ),
        }
    }
}

impl Incomplete {
    pub fn message(self) -> DisplayMessage {
        match self {
            Self::Shortened => say(
                "services.migration_check.incomplete.shortened",
                "A value arrived shortened, so the table cannot be compared",
                &[],
            ),
            Self::HeldBack => say(
                "services.migration_check.incomplete.held_back",
                "The connection held rows back, so the table cannot be compared",
                &[],
            ),
            Self::EndedEarly => say(
                "services.migration_check.incomplete.ended_early",
                "The result ended before the server finished it",
                &[],
            ),
            Self::Stopped => say(
                "services.migration_check.incomplete.stopped",
                "The server or the connection stopped the query",
                &[],
            ),
        }
    }
}

impl PlanError {
    pub fn message(&self) -> DisplayMessage {
        match self {
            Self::Version(found) => say(
                "services.migration_check.plan_error.version",
                "This plan is version {found_version}; this SQLly reads version {known_version}",
                &[
                    ("found_version", &found.to_string()),
                    ("known_version", &PLAN_VERSION.to_string()),
                ],
            ),
            Self::NoTables => say(
                "services.migration_check.plan_error.no_tables",
                "The plan has no tables to compare",
                &[],
            ),
            Self::NoColumns(table) => say(
                "services.migration_check.plan_error.no_columns",
                "{table_name} has no columns to compare",
                &[("table_name", &table.to_string())],
            ),
            Self::TableTwice(table) => say(
                "services.migration_check.plan_error.table_twice",
                "{table_name} is in the plan twice",
                &[("table_name", &table.to_string())],
            ),
            Self::ColumnTwice { table, column } => say(
                "services.migration_check.plan_error.column_twice",
                "Column {column_name} of {table_name} is matched twice",
                &[("column_name", column), ("table_name", &table.to_string())],
            ),
            Self::KeyNotMapped { table, column } => say(
                "services.migration_check.plan_error.key_not_matched",
                "Key column {column_name} of {table_name} is not compared",
                &[("column_name", column), ("table_name", &table.to_string())],
            ),
            Self::TimeZone(name) => say(
                "services.migration_check.plan_error.time_zone",
                "{time_zone} is not a time zone name like Europe/Berlin",
                &[("time_zone", name)],
            ),
            Self::Json(detail) => say(
                "services.migration_check.plan_error.unreadable",
                "The plan file could not be read: {detail}",
                &[("detail", detail)],
            ),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl ResumeError {
    pub fn message(&self) -> DisplayMessage {
        match self {
            Self::Io(error) => say(
                "services.migration_check.resume_error.unusable",
                "The progress file could not be used: {detail}",
                &[("detail", &error.to_string())],
            ),
            Self::OtherRun => say(
                "services.migration_check.resume_error.other_run",
                "The progress file belongs to another plan or other connections",
                &[],
            ),
            Self::Exists(path) => say(
                "services.migration_check.resume_error.exists",
                "{path} already holds a run; continue it or start again",
                &[("path", &path.display().to_string())],
            ),
        }
    }
}

impl StructureStatus {
    pub fn message(self) -> DisplayMessage {
        match self {
            Self::Checked => say(
                "services.migration_check.structure.checked",
                "Keys, constraints, indexes and automatic numbers were checked",
                &[],
            ),
            Self::Off => say(
                "services.migration_check.structure.off",
                "Keys, constraints, indexes and automatic numbers were not checked: the plan leaves them out",
                &[],
            ),
            Self::NotChecked => say(
                "services.migration_check.structure.not_checked",
                "Keys, constraints, indexes and automatic numbers were not checked: they could not be read, or the check was stopped",
                &[],
            ),
        }
    }
}

impl Finding {
    pub fn message(&self) -> DisplayMessage {
        let columns = self.columns.join(", ");
        let source = self.source_value.as_deref().unwrap_or("");
        let target = self.target_value.as_deref().unwrap_or("");
        let on = [("column_names", columns.as_str())];
        match self.kind {
            FindingKind::PrimaryKeyMissing => say(
                "services.migration_check.finding.primary_key_missing",
                "The primary key on {column_names} is missing",
                &on,
            ),
            FindingKind::UniqueMissing => say(
                "services.migration_check.finding.unique_missing",
                "The unique key on {column_names} is missing",
                &on,
            ),
            FindingKind::ForeignKeyMissing => say(
                "services.migration_check.finding.foreign_key_missing",
                "The foreign key on {column_names} is missing",
                &on,
            ),
            FindingKind::IndexMissing => say(
                "services.migration_check.finding.index_missing",
                "The index on {column_names} is missing",
                &on,
            ),
            FindingKind::FewerChecks => say(
                "services.migration_check.finding.fewer_checks",
                "The source has {source_count} check constraints, the target {target_count}",
                &[("source_count", source), ("target_count", target)],
            ),
            FindingKind::FewerSpecialIndexes => say(
                "services.migration_check.finding.fewer_special_indexes",
                "The source has {source_count} indexes on expressions or part of the table, the target {target_count}",
                &[("source_count", source), ("target_count", target)],
            ),
            FindingKind::NullsNowAllowed => say(
                "services.migration_check.finding.nulls_now_allowed",
                "The target accepts NULL in {column_names}; the source does not",
                &on,
            ),
            FindingKind::AutomaticNumberMissing => say(
                "services.migration_check.finding.automatic_number_missing",
                "The source numbers {column_names} by itself; the target does not",
                &on,
            ),
            FindingKind::AutomaticNumberBehind if self.source_value.is_none() => say(
                "services.migration_check.finding.automatic_number_behind_masked",
                "The next automatic number for {column_names} is lower than a value already in use, so inserts will fail",
                &on,
            ),
            FindingKind::AutomaticNumberBehind => say(
                "services.migration_check.finding.automatic_number_behind",
                "The next automatic number for {column_names} is {next_value}, but {highest_value} is already used, so inserts will fail",
                &[
                    ("column_names", &columns),
                    ("next_value", target),
                    ("highest_value", source),
                ],
            ),
            FindingKind::AutomaticNumberUnknown => say(
                "services.migration_check.finding.automatic_number_unknown",
                "The next automatic number for {column_names} could not be read",
                &on,
            ),
        }
    }
}

fn digits(d: Digits, round: &'static str, cut: &'static str, texts: [&str; 2]) -> DisplayMessage {
    let count = d.digits.to_string();
    let args = [("digit_count", count.as_str())];
    match d.mode {
        Rounding::Round => say(round, texts[0], &args),
        Rounding::Truncate => say(cut, texts[1], &args),
    }
}

impl Tolerances {
    /// One line per tolerance that is on; empty when strict.
    pub fn messages(&self) -> Vec<DisplayMessage> {
        let mut out = Vec::new();
        if let Some(d) = self.number_scale {
            out.push(digits(
                d,
                "services.migration_check.tolerance.numbers_rounded",
                "services.migration_check.tolerance.numbers_cut",
                [
                    "Numbers rounded to {digit_count} decimal places",
                    "Numbers cut to {digit_count} decimal places",
                ],
            ));
        }
        if let Some(d) = self.time_precision {
            out.push(digits(
                d,
                "services.migration_check.tolerance.times_rounded",
                "services.migration_check.tolerance.times_cut",
                [
                    "Times rounded to {digit_count} digits after the second",
                    "Times cut to {digit_count} digits after the second",
                ],
            ));
        }
        if let Some(zone) = &self.assume_time_zone {
            out.push(say(
                "services.migration_check.tolerance.time_zone",
                "Times without a time zone read as {time_zone}",
                &[("time_zone", zone)],
            ));
        }
        if self.ignore_char_padding {
            out.push(say(
                "services.migration_check.tolerance.char_padding",
                "Trailing spaces of fixed-length text ignored",
                &[],
            ));
        }
        if self.empty_text_is_null {
            out.push(say(
                "services.migration_check.tolerance.empty_is_null",
                "Empty text treated as NULL",
                &[],
            ));
        }
        if self.ignore_key_case {
            out.push(say(
                "services.migration_check.tolerance.key_case",
                "Upper and lower case ignored in key columns",
                &[],
            ));
        }
        if let Some(words) = &self.boolean_words {
            out.push(say(
                "services.migration_check.tolerance.boolean_words",
                "Text {yes_word} read as true and {no_word} as false",
                &[("yes_word", &words.yes), ("no_word", &words.no)],
            ));
        }
        match self.uuid_byte_order {
            UuidByteOrder::Standard => {}
            UuidByteOrder::SqlServer => out.push(say(
                "services.migration_check.tolerance.uuid_sql_server",
                "UUID bytes read in SQL Server order",
                &[],
            )),
            UuidByteOrder::MysqlSwapped => out.push(say(
                "services.migration_check.tolerance.uuid_mysql",
                "UUID bytes read in MySQL's time-swapped order",
                &[],
            )),
        }
        if self.large_objects == LargeObjects::Skip {
            out.push(say(
                "services.migration_check.tolerance.large_objects",
                "Large text and binary columns skipped",
                &[],
            ));
        }
        out
    }
}

impl TableReport {
    /// Everything a reader has to know before trusting this table's verdict.
    pub fn notes(&self) -> Vec<DisplayMessage> {
        let mut out = Vec::new();
        if let Some(why) = &self.not_run {
            out.push(why.message());
        }
        if self.source.is_none() || self.target.is_none() {
            return out;
        }
        if self.cut_short() {
            let parts = [
                ("done_count", grouped(self.ranges_done)),
                ("total_count", grouped(self.ranges)),
            ];
            let parts = parts.each_ref().map(|(name, n)| (*name, n.as_str()));
            out.push(if self.counts.differences() > 0 {
                say(
                    "services.migration_check.note.counts_minimum",
                    "Only {done_count} of {total_count} parts were compared, so these differences are a minimum. More rows may be missing, extra or changed: after repairing them, check this table again",
                    &parts,
                )
            } else {
                say(
                    "services.migration_check.note.partial",
                    "{done_count} of {total_count} parts were compared",
                    &parts,
                )
            });
        }
        if !self.skipped_source_columns.is_empty() {
            out.push(say(
                "services.migration_check.note.source_columns",
                "Source columns not compared: {column_names}",
                &[("column_names", &self.skipped_source_columns.join(", "))],
            ));
        }
        if !self.skipped_target_columns.is_empty() {
            out.push(say(
                "services.migration_check.note.target_columns",
                "Target columns not compared: {column_names}",
                &[("column_names", &self.skipped_target_columns.join(", "))],
            ));
        }
        let skipped: Vec<&str> = self
            .columns
            .iter()
            .filter(|c| c.skipped)
            .map(|c| c.source.as_str())
            .collect();
        if !skipped.is_empty() {
            out.push(say(
                "services.migration_check.note.large_columns",
                "Large columns skipped: {column_names}",
                &[("column_names", &skipped.join(", "))],
            ));
        }
        let masked: Vec<&str> = self
            .columns
            .iter()
            .filter(|c| c.masked)
            .map(|c| c.source.as_str())
            .collect();
        if !masked.is_empty() {
            out.push(say(
                "services.migration_check.note.masked_columns",
                "Masked or redacted for this login, so not compared: {column_names}",
                &[("column_names", &masked.join(", "))],
            ));
        }
        for doubt in self.doubts.iter().filter(|doubt| !doubt.accepted) {
            out.push(match doubt.about {
                DoubtAbout::Redaction => say(
                    "services.migration_check.note.redaction_unknown",
                    "Whether the server redacts these values could not be determined, so this is not called a match",
                    &[],
                ),
                DoubtAbout::RowFilters => say(
                    "services.migration_check.note.row_filters_unknown",
                    "Whether the server keeps rows from this login could not be determined, so this is not called a match",
                    &[],
                ),
                DoubtAbout::Identity => say(
                    "services.migration_check.note.identity_unknown",
                    "Both sides may be this same table; that could not be determined, so this is not called a match",
                    &[],
                ),
                // Said of the whole database, and by the activity below.
                DoubtAbout::MissingTables | DoubtAbout::Changes => continue,
            });
        }
        if self.source_activity == Activity::Changed {
            out.push(say(
                "services.migration_check.note.source_changed",
                "The source changed while it was read",
                &[],
            ));
        }
        if self.target_activity == Activity::Changed {
            out.push(say(
                "services.migration_check.note.target_changed",
                "The target changed while it was read",
                &[],
            ));
        }
        if self.ranges_done > 0
            && (self.source_activity == Activity::Unknown
                || self.target_activity == Activity::Unknown)
        {
            out.push(say(
                "services.migration_check.note.activity_unknown",
                "Whether the data changed during the check could not be seen",
                &[],
            ));
        }
        if self.source_activity == Activity::SameTwice
            || self.target_activity == Activity::SameTwice
        {
            out.push(say(
                "services.migration_check.note.same_twice",
                "Changes could not be watched for, so all rows were read twice, with the same result. A change that was undone in between would not show",
                &[],
            ));
        }
        if self.resolved_on_reread > 0 {
            out.push(say(
                "services.migration_check.note.settled",
                "{count} differences were gone when the rows were read again",
                &[("count", &grouped(self.resolved_on_reread))],
            ));
        }
        if self.key.is_empty() && self.compared_columns() > 0 {
            out.push(say(
                "services.migration_check.note.no_key",
                "No usable key: whole rows were compared, so a changed row counts as one missing and one extra",
                &[],
            ));
        }
        if self.counts.repeated_keys > 0 && !self.key.is_empty() {
            out.push(say(
                "services.migration_check.note.repeated_keys",
                "{count} rows share their key with another row",
                &[("count", &grouped(self.counts.repeated_keys))],
            ));
        }
        let tolerated: u64 = self.columns.iter().map(|c| c.tolerated).sum();
        if tolerated > 0 {
            out.push(tolerated_note(tolerated));
        }
        let totals: Vec<&str> = self
            .columns
            .iter()
            .filter(|c| c.totals_agree() == Some(false))
            .map(|c| c.source.as_str())
            .collect();
        if !totals.is_empty() {
            out.push(say(
                "services.migration_check.note.totals_differ",
                "Totals differ in: {column_names}",
                &[("column_names", &totals.join(", "))],
            ));
        }
        if let Some(finished) = self
            .finished_at
            .as_deref()
            .filter(|_| self.from_earlier_run)
        {
            out.push(say(
                "services.migration_check.note.earlier_run",
                "Kept from the interrupted run, finished {finished_at}",
                &[("finished_at", finished)],
            ));
        }
        out
    }
}

fn tolerated_note(count: u64) -> DisplayMessage {
    say(
        "services.migration_check.note.tolerated",
        "Tolerances changed {count} values before they were compared",
        &[("count", &grouped(count))],
    )
}

impl Doubt {
    /// What is unknown on the named connection and what would settle it, or
    /// that the plan accepts it.
    pub fn messages(&self, connection: &str) -> Vec<DisplayMessage> {
        let name = ("connection_name", connection);
        let mut out = vec![match (self.about, self.accepted) {
            (DoubtAbout::Redaction, false) => say(
                "services.migration_check.remark.redaction_unknown",
                "{connection_name}: this login may not see whether Oracle redacts values, so none of its tables is called a match. A DBA can allow it: {grant_statements}",
                &[name, ("grant_statements", &self.detail)],
            ),
            (DoubtAbout::Redaction, true) => say(
                "services.migration_check.remark.redaction_accepted",
                "ACCEPTED, NOT VERIFIED: {connection_name} did not let this login see whether Oracle redacts values. The plan accepts that, and the values were compared as shown. To verify it, a DBA can run: {grant_statements}",
                &[name, ("grant_statements", &self.detail)],
            ),
            (DoubtAbout::RowFilters, false) => say(
                "services.migration_check.remark.row_filters_unknown",
                "{connection_name}: the server did not say whether a row security policy keeps rows from this login, so tables are not called a match. Use a login that owns the tables or may view their definitions, or accept it in the plan",
                &[name],
            ),
            (DoubtAbout::RowFilters, true) => say(
                "services.migration_check.remark.row_filters_accepted",
                "ACCEPTED, NOT VERIFIED: {connection_name} did not say whether a row security policy keeps rows from this login. The plan accepts that, and the rows were compared as shown",
                &[name],
            ),
            (DoubtAbout::MissingTables, false) => say(
                "services.migration_check.remark.tables_may_be_missing",
                "{connection_name}: the server does not list tables this login may not read, so some may be missing here. Check only schemas it may read, use a login that may read them all, or accept it in the plan",
                &[name],
            ),
            (DoubtAbout::MissingTables, true) => say(
                "services.migration_check.remark.missing_tables_accepted",
                "ACCEPTED, NOT VERIFIED: {connection_name} may hold tables this login is not told about. The plan accepts that, and only the tables listed here were compared",
                &[name],
            ),
            (DoubtAbout::Identity, false) => say(
                "services.migration_check.remark.identity_unknown",
                "Both connections may lead to the same database: the servers give the same names and did not say more. Tables of the same name are not called a match. If these are two databases, such as a copy of a whole server, accept it in the plan",
                &[],
            ),
            (DoubtAbout::Identity, true) => say(
                "services.migration_check.remark.identity_accepted",
                "ACCEPTED, NOT VERIFIED: the servers did not show that both connections lead to different databases. The plan says they do",
                &[],
            ),
            (DoubtAbout::Changes, false) => say(
                "services.migration_check.remark.changes_unknown",
                "{connection_name}: whether the data changed during the check could not be seen, so tables are not called a match",
                &[name],
            ),
            (DoubtAbout::Changes, true) => say(
                "services.migration_check.remark.changes_accepted",
                "ACCEPTED, NOT VERIFIED: {connection_name} did not let this login watch for changes. The plan accepts that, so the data was read once, and a change during the check may have gone unnoticed",
                &[name],
            ),
        }];
        if self.about == DoubtAbout::MissingTables && !self.detail.is_empty() {
            out.push(say(
                "services.migration_check.remark.schemas_unseen",
                "{connection_name}: this login sees no table in {schema_names}",
                &[name, ("schema_names", &self.detail)],
            ));
        }
        out
    }
}

impl Report {
    /// What must be read together with the outcome.
    pub fn remarks(&self) -> Vec<DisplayMessage> {
        let mut out = Vec::new();
        if self.cancelled && self.outcome != Outcome::Cancelled {
            out.push(Outcome::Cancelled.message());
        }
        let cut_short = |t: &&TableReport| t.cut_short() && t.counts.differences() > 0;
        let minimum = self.tables.iter().filter(cut_short).count();
        if minimum > 0 {
            out.push(say(
                "services.migration_check.remark.counts_minimum",
                "Tables with differences that were not read to the end: {count}. More of their rows may differ than are counted and shown here",
                &[("count", &grouped(minimum as u64))],
            ));
        }
        if self.tolerated() > 0 {
            out.push(tolerated_note(self.tolerated()));
        }
        for doubt in self.doubts() {
            let side = match doubt.side {
                Some(SideName::Target) => &self.target,
                _ => &self.source,
            };
            out.extend(doubt.messages(&side.connection));
        }
        out
    }

    pub fn summary(&self) -> DisplayMessage {
        let n = |v| grouped(self.count(v) as u64);
        say(
            "services.migration_check.summary",
            "{matched} matched, {different} different, {not_comparable} not comparable, {not_checked} not checked",
            &[
                ("matched", &n(Verdict::Matched)),
                ("different", &n(Verdict::Different)),
                ("not_comparable", &n(Verdict::NotComparable)),
                ("not_checked", &n(Verdict::NotChecked)),
            ],
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_grouped() {
        assert_eq!(grouped(0), "0");
        assert_eq!(grouped(999), "999");
        assert_eq!(grouped(1_234_567), "1,234,567");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn few_files_are_a_warning_only_with_oracle_opened_here() {
        let side = |database_type, route| {
            let secret = sqlly_core::SecretRef {
                provider: sqlly_core::SecretProvider::InMemory,
                key: "k".into(),
            };
            let mut profile = sqlly_core::ConnectionProfile::sql_login("n", "h", "u", secret);
            profile.database_type = database_type;
            profile.route = route;
            Side::new(
                profile,
                crate::Services::new().queries.clone(),
                crate::masking::MaskingRules::default(),
            )
            .unwrap()
        };
        let relay = ConnectionRoute::ViaRelay {
            relay_device_id: "d".into(),
            pair_id: "p".into(),
            relay_hint: None,
        };
        use sqlly_core::DatabaseType;
        let oracle = side(DatabaseType::Oracle, ConnectionRoute::Direct);
        let far = side(DatabaseType::Oracle, relay.clone());
        let pg = side(DatabaseType::Postgres, ConnectionRoute::Direct);
        let warns = |a, b, limit| few_files_warning(a, b, limit).is_some();
        assert!(warns(&oracle, &pg, Some(256)) && warns(&pg, &oracle, Some(1_023)));
        assert!(warns(&far, &oracle, Some(256)));
        assert!(!warns(&oracle, &pg, Some(1_024)) && !warns(&oracle, &pg, None));
        assert!(!warns(&pg, &pg, Some(256)) && !warns(&far, &pg, Some(256)));
        let text = few_files_warning(&oracle, &pg, Some(256))
            .unwrap()
            .to_string();
        assert!(text.contains("only 256 files"), "{text}");
    }

    #[test]
    fn every_reason_a_table_did_not_match_is_said() {
        let mut table = super::super::report::tests::matched();
        assert!(table.notes().is_empty());
        table.source_activity = Activity::Changed;
        table.skipped_source_columns = vec!["a".into(), "b".into()];
        let notes: Vec<String> = table.notes().iter().map(ToString::to_string).collect();
        assert_eq!(
            notes,
            [
                "Source columns not compared: a, b",
                "The source changed while it was read"
            ]
        );
    }
}
