//! View model of the SQL to KQL translator tab: the SQL being translated, the
//! last translation, the mapping and caveat rows shown under the split, the
//! selected row and the typing debounce. Pure (no gpui), so the row building,
//! the localized-key tables and the debounce are unit-tested directly.

use sqlly_lang::kql::sql_to_kql::{
    CaveatKind, MappingKind, Severity, Span, Translation, UnsupportedKind, Verdict, translate_tsql,
};

/// Shown as placeholder text in the empty SQL pane. Code, not prose, so it is
/// not a catalog string.
/// Written against `StormEvents` (Microsoft's public Samples database), so
/// the translation can be opened and run as it is.
pub const EXAMPLE_SQL: &str = "SELECT TOP 10 State, COUNT(*) AS Storms\nFROM StormEvents\nWHERE EventType = 'Flood'\nGROUP BY State\nORDER BY Storms DESC";

/// Quiet period after the last keystroke before the SQL is re-translated.
/// Translation is local and fast; this only avoids re-laying-out the KQL
/// pane on every character of a paste or a burst of typing.
pub const DEBOUNCE_MS: u64 = 120;

/// Typing debounce: every edit takes a new token, and a timer that wakes up
/// holding a stale token does nothing.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Debounce {
    token: u64,
}

impl Debounce {
    /// Start a new quiet period; the returned token is the only one that
    /// may still fire.
    pub fn bump(&mut self) -> u64 {
        self.token = self.token.wrapping_add(1);
        self.token
    }

    pub fn is_current(&self, token: u64) -> bool {
        self.token == token
    }
}

/// What a row under the split stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowKind {
    Mapping(MappingKind),
    Caveat {
        kind: CaveatKind,
        severity: Severity,
    },
}

/// One selectable row: a clause mapping, or every caveat of one kind (with
/// each SQL range it applies to), and the source ranges it highlights.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub kind: RowKind,
    /// Every SQL range the row covers, in source order; never empty. A
    /// mapping has one; a grouped caveat one per occurrence.
    pub sql_ranges: Vec<Span>,
    /// `None` for caveats: they point at SQL only.
    pub kql_range: Option<Span>,
    /// 1-based SQL line of each range (deduplicated, ascending).
    pub lines: Vec<usize>,
    /// The SQL each range covers (see [`excerpts_of`]), computed once when
    /// the row is built so painting the list never re-reads the SQL.
    pub excerpts: Vec<String>,
    /// A sort or limit mapping that shares its KQL stage with the other one:
    /// `ORDER BY … TOP n` became a single `top n by …`.
    pub merged_top: bool,
}

impl Row {
    /// The catalog key of the row's main text.
    pub fn text_key(&self) -> &'static str {
        match self.kind {
            RowKind::Mapping(MappingKind::Sort) if self.merged_top => "sql_to_kql.mapping.sort_top",
            RowKind::Mapping(MappingKind::Limit) if self.merged_top => {
                "sql_to_kql.mapping.limit_top"
            }
            RowKind::Mapping(kind) => mapping_label_key(kind),
            RowKind::Caveat { kind, .. } => caveat_text_key(kind),
        }
    }

    pub fn is_caveat(&self) -> bool {
        matches!(self.kind, RowKind::Caveat { .. })
    }

    /// The range revealed when the row is selected: its first occurrence.
    pub fn sql_range(&self) -> Span {
        self.sql_ranges[0]
    }

    /// The first SQL line the row points at.
    pub fn line(&self) -> usize {
        self.lines[0]
    }
}

/// The SQL each range covers, whitespace collapsed, empty ones and repeats
/// dropped: the affected columns or clauses of a caveat.
pub fn excerpts_of(sql: &str, ranges: &[Span]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for r in ranges {
        let Some(text) = sql.get(r.start..r.end) else {
            continue;
        };
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if !text.is_empty() && !out.contains(&text) {
            out.push(text);
        }
    }
    out
}

/// Which list the segmented control under the verdict shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListTab {
    Caveats,
    Mappings,
}

/// What the KQL pane shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KqlPane<'a> {
    /// No SQL yet.
    Empty,
    Kql(&'a str),
    /// No partial output, only the reasons (the error caveats).
    Unsupported,
}

#[derive(Debug, Default)]
pub struct TranslatorModel {
    sql: String,
    /// `None` while the SQL is blank.
    translation: Option<Translation>,
    caveats: Vec<Row>,
    mappings: Vec<Row>,
    /// The list the user picked; `None` follows the translation (caveats
    /// when there are any, else mappings).
    chosen_tab: Option<ListTab>,
    /// Index into the shown list.
    selected: Option<usize>,
    /// Counts translations, so the view can key what it derives from the
    /// KQL (its syntax tokens) on the translation instead of on each paint.
    revision: u64,
    pub debounce: Debounce,
}

impl TranslatorModel {
    pub fn new() -> Self {
        Self::default()
    }

    /// Translate `sql` now and rebuild the rows. Keeps the selection only
    /// when the same row (kind and first SQL range) is still in the list.
    pub fn set_sql(&mut self, sql: &str) {
        let previous = self.selected_row().cloned();
        self.revision = self.revision.wrapping_add(1);
        self.sql = sql.to_string();
        self.translation = (!sql.trim().is_empty()).then(|| translate_tsql(sql));
        let (caveats, mappings) = self
            .translation
            .as_ref()
            .map(|t| build_rows(sql, t))
            .unwrap_or_default();
        self.caveats = caveats;
        self.mappings = mappings;
        self.selected = previous.and_then(|p| {
            self.rows()
                .iter()
                .position(|r| r.kind == p.kind && r.sql_range() == p.sql_range())
        });
    }

    pub fn sql(&self) -> &str {
        &self.sql
    }

    /// Changes whenever the SQL is (re)translated.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn translation(&self) -> Option<&Translation> {
        self.translation.as_ref()
    }

    /// The caveat rows, one per caveat kind, most severe first.
    pub fn caveats(&self) -> &[Row] {
        &self.caveats
    }

    /// The clause mappings in pipeline order.
    pub fn mappings(&self) -> &[Row] {
        &self.mappings
    }

    /// The list shown under the verdict.
    pub fn tab(&self) -> ListTab {
        self.chosen_tab
            .unwrap_or(if self.caveats.is_empty() && !self.mappings.is_empty() {
                ListTab::Mappings
            } else {
                ListTab::Caveats
            })
    }

    /// Show `tab`'s list; the selection belongs to the old list and is cleared.
    pub fn set_tab(&mut self, tab: ListTab) {
        if self.tab() != tab {
            self.selected = None;
        }
        self.chosen_tab = Some(tab);
    }

    /// The rows of the shown list.
    pub fn rows(&self) -> &[Row] {
        match self.tab() {
            ListTab::Caveats => &self.caveats,
            ListTab::Mappings => &self.mappings,
        }
    }

    pub fn kql(&self) -> Option<&str> {
        self.translation.as_ref().and_then(|t| t.kql.as_deref())
    }

    pub fn pane(&self) -> KqlPane<'_> {
        match &self.translation {
            None => KqlPane::Empty,
            Some(t) => match t.kql.as_deref() {
                Some(kql) => KqlPane::Kql(kql),
                None => KqlPane::Unsupported,
            },
        }
    }

    pub fn verdict(&self) -> Option<Verdict> {
        self.translation.as_ref().map(|t| t.verdict)
    }

    pub fn mapping_count(&self) -> usize {
        self.mappings.len()
    }

    /// Caveat lines (kinds), not occurrences: what the Caveats list shows.
    pub fn caveat_count(&self) -> usize {
        self.caveats.len()
    }

    /// The verdict line's one deciding fact after the verdict word: how many
    /// caveat lines carry the most severe non-blocking severity ("1
    /// warning", "2 notes"). `None` when there are none (or the query is
    /// blocked, where the list already holds only the blocking reasons).
    pub fn verdict_detail(&self) -> Option<(&'static str, usize)> {
        let count = |severity: Severity| {
            self.caveats
                .iter()
                .filter(|r| matches!(r.kind, RowKind::Caveat { severity: s, .. } if s == severity))
                .count()
        };
        if self.verdict() != Some(Verdict::TranslatedWithCaveats) {
            return None;
        }
        let (warnings, notes) = (count(Severity::Warning), count(Severity::Info));
        if warnings > 0 {
            Some((
                plural_key(warnings, "sql_to_kql.verdict.warning_count"),
                warnings,
            ))
        } else if notes > 0 {
            Some((plural_key(notes, "sql_to_kql.verdict.note_count"), notes))
        } else {
            None
        }
    }

    pub fn selected(&self) -> Option<usize> {
        self.selected
    }

    pub fn selected_row(&self) -> Option<&Row> {
        self.selected.and_then(|i| self.rows().get(i))
    }

    /// Select row `index` of the shown list (ignored when out of range)
    /// and return it.
    pub fn select(&mut self, index: usize) -> Option<Row> {
        let row = self.rows().get(index).cloned()?;
        self.selected = Some(index);
        Some(row)
    }

    /// Move the selection by `delta` rows, clamped to the list; with nothing
    /// selected, down starts at the first row and up at the last.
    pub fn move_selection(&mut self, delta: isize) -> Option<Row> {
        if self.rows().is_empty() {
            return None;
        }
        let last = self.rows().len() - 1;
        let next = match self.selected {
            None if delta < 0 => last,
            None => 0,
            Some(i) => i.saturating_add_signed(delta).min(last),
        };
        self.select(next)
    }
}

/// The SELECT list has no mapping of its own: its expressions land in the
/// `summarize` stage (with aggregates) or the `project` stage. A range that
/// sits before the FROM source is in the select list.
fn select_list_stage(translation: &Translation, range: Span) -> Option<Span> {
    let source = translation
        .mappings
        .iter()
        .find(|m| m.kind == MappingKind::Source)?;
    if range.start >= source.sql_range.start {
        return None;
    }
    [MappingKind::Aggregate, MappingKind::Project]
        .into_iter()
        .find_map(|kind| translation.mappings.iter().find(|m| m.kind == kind))
        .map(|m| m.kql_range)
}

/// The caveat rows and the mapping rows. Caveats of one kind collapse into
/// a single row listing every range they apply to (three renamed join
/// columns are one line, not three); rows go blocking, then warnings, then
/// notes, each by first occurrence. Mappings keep pipeline order.
pub fn build_rows(sql: &str, translation: &Translation) -> (Vec<Row>, Vec<Row>) {
    let mut caveats: Vec<Row> = Vec::new();
    for c in &translation.caveats {
        let kind = RowKind::Caveat {
            kind: c.kind,
            severity: c.severity,
        };
        match caveats.iter_mut().find(|r| r.kind == kind) {
            Some(row) => {
                if !row.sql_ranges.contains(&c.sql_range) {
                    row.sql_ranges.push(c.sql_range);
                }
            }
            None => caveats.push(Row {
                kind,
                sql_ranges: vec![c.sql_range],
                kql_range: None,
                lines: Vec::new(),
                excerpts: Vec::new(),
                merged_top: false,
            }),
        }
    }
    for row in &mut caveats {
        row.sql_ranges.sort_by_key(|r| (r.start, r.end));
        row.lines = row
            .sql_ranges
            .iter()
            .map(|r| line_of(sql, r.start))
            .collect();
        row.lines.dedup();
        row.excerpts = excerpts_of(sql, &row.sql_ranges);
        // The KQL side lights up too: the stage of the narrowest clause
        // mapping whose SQL holds the caveat's first range (COUNT(DISTINCT b)
        // → the summarize stage holding dcount(b)).
        let first = row.sql_range();
        row.kql_range = translation
            .mappings
            .iter()
            .filter(|m| m.sql_range.start <= first.start && first.end <= m.sql_range.end)
            .min_by_key(|m| m.sql_range.end - m.sql_range.start)
            .map(|m| m.kql_range)
            .or_else(|| select_list_stage(translation, first));
    }
    caveats.sort_by_key(|r| {
        let severity = match r.kind {
            RowKind::Caveat { severity, .. } => severity,
            RowKind::Mapping(_) => Severity::Info,
        };
        (
            std::cmp::Reverse(severity),
            r.sql_range().start,
            r.sql_range().end,
        )
    });
    let mappings = translation
        .mappings
        .iter()
        .map(|m| Row {
            kind: RowKind::Mapping(m.kind),
            sql_ranges: vec![m.sql_range],
            kql_range: Some(m.kql_range),
            lines: vec![line_of(sql, m.sql_range.start)],
            excerpts: excerpts_of(sql, &[m.sql_range]),
            merged_top: matches!(m.kind, MappingKind::Sort | MappingKind::Limit)
                && translation
                    .mappings
                    .iter()
                    .any(|o| o.kind != m.kind && o.kql_range == m.kql_range),
        })
        .collect();
    (caveats, mappings)
}

/// Catalog key and placeholder value of the "Line 3" / "Lines 3, 7" cell.
pub fn lines_label(lines: &[usize]) -> (&'static str, String) {
    let joined = lines
        .iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    if lines.len() == 1 {
        ("sql_to_kql.list.line", joined)
    } else {
        ("sql_to_kql.list.lines", joined)
    }
}

/// `base` for counts other than one, `base` + `_one` for exactly one. The
/// keys are literal at every caller so the catalog coverage check sees them.
fn plural_key(count: usize, base: &'static str) -> &'static str {
    match (base, count) {
        ("sql_to_kql.verdict.warning_count", 1) => "sql_to_kql.verdict.warning_count_one",
        ("sql_to_kql.verdict.note_count", 1) => "sql_to_kql.verdict.note_count_one",
        _ => base,
    }
}

/// 1-based line of byte `offset` in `text` (clamped to the text).
pub fn line_of(text: &str, offset: usize) -> usize {
    let end = offset.min(text.len());
    text.as_bytes()[..end]
        .iter()
        .filter(|b| **b == b'\n')
        .count()
        + 1
}

pub fn verdict_label_key(verdict: Option<Verdict>) -> &'static str {
    match verdict {
        None => "sql_to_kql.verdict.empty",
        Some(Verdict::Verified) => "sql_to_kql.verdict.translated",
        Some(Verdict::TranslatedWithCaveats) => "sql_to_kql.verdict.translated_with_caveats",
        Some(Verdict::Unsupported) => "sql_to_kql.verdict.unsupported",
    }
}

pub fn severity_label_key(severity: Severity) -> &'static str {
    match severity {
        Severity::Info => "sql_to_kql.severity.info",
        Severity::Warning => "sql_to_kql.severity.warning",
        Severity::Error => "sql_to_kql.severity.error",
    }
}

pub fn mapping_label_key(kind: MappingKind) -> &'static str {
    match kind {
        MappingKind::Source => "sql_to_kql.mapping.source",
        MappingKind::Join => "sql_to_kql.mapping.join",
        MappingKind::Filter => "sql_to_kql.mapping.filter",
        MappingKind::Aggregate => "sql_to_kql.mapping.aggregate",
        MappingKind::Having => "sql_to_kql.mapping.having",
        MappingKind::Project => "sql_to_kql.mapping.project",
        MappingKind::Distinct => "sql_to_kql.mapping.distinct",
        MappingKind::Sort => "sql_to_kql.mapping.sort",
        MappingKind::Limit => "sql_to_kql.mapping.limit",
    }
}

pub fn caveat_text_key(kind: CaveatKind) -> &'static str {
    use CaveatKind as C;
    match kind {
        C::Unsupported(u) => unsupported_text_key(u),
        C::CaseInsensitiveComparison => "sql_to_kql.caveat.case_insensitive_comparison",
        C::StringOrderingCaseSensitive => "sql_to_kql.caveat.string_ordering_case_sensitive",
        C::ThreeValuedLogic => "sql_to_kql.caveat.three_valued_logic",
        C::NullVsEmptyString => "sql_to_kql.caveat.null_vs_empty_string",
        C::TypedNull => "sql_to_kql.caveat.typed_null",
        C::DateLiteral => "sql_to_kql.caveat.date_literal",
        C::ExplicitJoinKind => "sql_to_kql.caveat.explicit_join_kind",
        C::JoinColumnsRenamed => "sql_to_kql.caveat.join_columns_renamed",
        C::JoinSelectStar => "sql_to_kql.caveat.join_select_star",
        C::CountDistinctExact => "sql_to_kql.caveat.count_distinct_exact",
        C::AvgReturnsReal => "sql_to_kql.caveat.avg_returns_real",
        C::SortDirectionDefaulted => "sql_to_kql.caveat.sort_direction_defaulted",
        C::TopWithoutOrder => "sql_to_kql.caveat.top_without_order",
        C::LocalTimeIsUtc => "sql_to_kql.caveat.local_time_is_utc",
        C::LenTrailingSpaces => "sql_to_kql.caveat.len_trailing_spaces",
        C::CoalesceSkipsEmptyStrings => "sql_to_kql.caveat.coalesce_skips_empty_strings",
        C::ConvertStyleIgnored => "sql_to_kql.caveat.convert_style_ignored",
        C::LikeAsRegex => "sql_to_kql.caveat.like_as_regex",
        C::SchemaQualifierDropped => "sql_to_kql.caveat.schema_qualifier_dropped",
        C::DatabaseQualifierDropped => "sql_to_kql.caveat.database_qualifier_dropped",
        C::CaseSensitiveColumnMatch => "sql_to_kql.caveat.case_sensitive_column_match",
        C::OutputColumnRenamed => "sql_to_kql.caveat.output_column_renamed",
        C::TimeZoneOffsetDropped => "sql_to_kql.caveat.time_zone_offset_dropped",
    }
}

pub fn unsupported_text_key(kind: UnsupportedKind) -> &'static str {
    use UnsupportedKind as U;
    match kind {
        U::Syntax => "sql_to_kql.unsupported.syntax",
        U::Subquery => "sql_to_kql.unsupported.subquery",
        U::WindowFunction => "sql_to_kql.unsupported.window_function",
        U::CommonTableExpression => "sql_to_kql.unsupported.common_table_expression",
        U::SetOperation => "sql_to_kql.unsupported.set_operation",
        U::DataModification => "sql_to_kql.unsupported.data_modification",
        U::SchemaDefinition => "sql_to_kql.unsupported.schema_definition",
        U::Procedure => "sql_to_kql.unsupported.procedure",
        U::Variable => "sql_to_kql.unsupported.variable",
        U::MultipleStatements => "sql_to_kql.unsupported.multiple_statements",
        U::CrossJoinOrApply => "sql_to_kql.unsupported.cross_join_or_apply",
        U::ImplicitJoin => "sql_to_kql.unsupported.implicit_join",
        U::JoinCondition => "sql_to_kql.unsupported.join_condition",
        U::Function => "sql_to_kql.unsupported.function",
        U::DataType => "sql_to_kql.unsupported.data_type",
        U::TopPercentOrTies => "sql_to_kql.unsupported.top_percent_or_ties",
        U::Offset => "sql_to_kql.unsupported.offset",
        U::TableHint => "sql_to_kql.unsupported.table_hint",
        U::QueryHint => "sql_to_kql.unsupported.query_hint",
        U::ForClause => "sql_to_kql.unsupported.for_clause",
        U::Pivot => "sql_to_kql.unsupported.pivot",
        U::MissingFrom => "sql_to_kql.unsupported.missing_from",
        U::NonGroupedColumn => "sql_to_kql.unsupported.non_grouped_column",
        U::NullComparison => "sql_to_kql.unsupported.null_comparison",
        U::LikePattern => "sql_to_kql.unsupported.like_pattern",
        U::UnknownTable => "sql_to_kql.unsupported.unknown_table",
        U::TooComplex => "sql_to_kql.unsupported.too_complex",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_UNSUPPORTED: [UnsupportedKind; 27] = [
        UnsupportedKind::Syntax,
        UnsupportedKind::Subquery,
        UnsupportedKind::WindowFunction,
        UnsupportedKind::CommonTableExpression,
        UnsupportedKind::SetOperation,
        UnsupportedKind::DataModification,
        UnsupportedKind::SchemaDefinition,
        UnsupportedKind::Procedure,
        UnsupportedKind::Variable,
        UnsupportedKind::MultipleStatements,
        UnsupportedKind::CrossJoinOrApply,
        UnsupportedKind::ImplicitJoin,
        UnsupportedKind::JoinCondition,
        UnsupportedKind::Function,
        UnsupportedKind::DataType,
        UnsupportedKind::TopPercentOrTies,
        UnsupportedKind::Offset,
        UnsupportedKind::TableHint,
        UnsupportedKind::QueryHint,
        UnsupportedKind::ForClause,
        UnsupportedKind::Pivot,
        UnsupportedKind::MissingFrom,
        UnsupportedKind::NonGroupedColumn,
        UnsupportedKind::NullComparison,
        UnsupportedKind::LikePattern,
        UnsupportedKind::UnknownTable,
        UnsupportedKind::TooComplex,
    ];

    const ALL_CAVEATS: [CaveatKind; 23] = [
        CaveatKind::CaseInsensitiveComparison,
        CaveatKind::StringOrderingCaseSensitive,
        CaveatKind::ThreeValuedLogic,
        CaveatKind::NullVsEmptyString,
        CaveatKind::TypedNull,
        CaveatKind::DateLiteral,
        CaveatKind::ExplicitJoinKind,
        CaveatKind::JoinColumnsRenamed,
        CaveatKind::JoinSelectStar,
        CaveatKind::CountDistinctExact,
        CaveatKind::AvgReturnsReal,
        CaveatKind::SortDirectionDefaulted,
        CaveatKind::TopWithoutOrder,
        CaveatKind::LocalTimeIsUtc,
        CaveatKind::LenTrailingSpaces,
        CaveatKind::CoalesceSkipsEmptyStrings,
        CaveatKind::ConvertStyleIgnored,
        CaveatKind::LikeAsRegex,
        CaveatKind::SchemaQualifierDropped,
        CaveatKind::DatabaseQualifierDropped,
        CaveatKind::CaseSensitiveColumnMatch,
        CaveatKind::OutputColumnRenamed,
        CaveatKind::TimeZoneOffsetDropped,
    ];

    const ALL_MAPPINGS: [MappingKind; 9] = [
        MappingKind::Source,
        MappingKind::Join,
        MappingKind::Filter,
        MappingKind::Aggregate,
        MappingKind::Having,
        MappingKind::Project,
        MappingKind::Distinct,
        MappingKind::Sort,
        MappingKind::Limit,
    ];

    /// Every caveat (including each unsupported construct) has its own
    /// catalog entry, and no two kinds share an explanation.
    #[test]
    fn every_caveat_kind_has_a_distinct_catalog_entry() {
        let mut keys: Vec<&str> = ALL_CAVEATS
            .iter()
            .copied()
            .chain(ALL_UNSUPPORTED.iter().map(|u| CaveatKind::Unsupported(*u)))
            .map(caveat_text_key)
            .collect();
        for key in &keys {
            assert!(sqlly_i18n::contains_key(key), "missing catalog entry {key}");
        }
        let total = keys.len();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), total, "two caveat kinds share a key");
    }

    #[test]
    fn mapping_severity_and_verdict_labels_are_in_the_catalog() {
        let mut keys: Vec<&str> = ALL_MAPPINGS.iter().map(|m| mapping_label_key(*m)).collect();
        keys.extend([Severity::Info, Severity::Warning, Severity::Error].map(severity_label_key));
        keys.extend(
            [
                None,
                Some(Verdict::Verified),
                Some(Verdict::TranslatedWithCaveats),
                Some(Verdict::Unsupported),
            ]
            .map(verdict_label_key),
        );
        for key in &keys {
            assert!(sqlly_i18n::contains_key(key), "missing catalog entry {key}");
        }
        let total = keys.len();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), total);
    }

    #[test]
    fn the_example_translates_with_a_mapping_per_clause() {
        let mut model = TranslatorModel::new();
        model.set_sql(EXAMPLE_SQL);
        assert_ne!(model.verdict(), Some(Verdict::Unsupported));
        let KqlPane::Kql(kql) = model.pane() else {
            panic!("example should translate: {:?}", model.translation());
        };
        assert!(kql.contains("summarize"), "{kql}");
        let kinds: Vec<MappingKind> = model
            .mappings()
            .iter()
            .filter_map(|r| match r.kind {
                RowKind::Mapping(k) => Some(k),
                RowKind::Caveat { .. } => None,
            })
            .collect();
        for expected in [
            MappingKind::Source,
            MappingKind::Filter,
            MappingKind::Aggregate,
            MappingKind::Sort,
            MappingKind::Limit,
        ] {
            assert!(kinds.contains(&expected), "{expected:?} in {kinds:?}");
        }
        // Each mapping's ranges point into the texts it came from.
        for row in model.caveats().iter().chain(model.mappings()) {
            assert!(row.sql_ranges.iter().all(|r| r.end <= EXAMPLE_SQL.len()));
            if let Some(k) = row.kql_range {
                assert!(k.end <= kql.len() && k.start < k.end);
            }
        }
    }

    #[test]
    fn caveats_sort_by_severity_and_mappings_keep_pipeline_order() {
        let sql = "SELECT TOP 5 a, COUNT(DISTINCT b) AS n\nFROM dbo.T\nWHERE s = 'x'\nGROUP BY a";
        let t = translate_tsql(sql);
        assert_eq!(t.verdict, Verdict::TranslatedWithCaveats, "{t:?}");
        let (caveats, mappings) = build_rows(sql, &t);
        assert!(caveats.iter().all(Row::is_caveat));
        assert!(mappings.iter().all(|r| !r.is_caveat()));
        let severities: Vec<Severity> = caveats
            .iter()
            .map(|r| match r.kind {
                RowKind::Caveat { severity, .. } => severity,
                RowKind::Mapping(_) => unreachable!(),
            })
            .collect();
        let mut sorted = severities.clone();
        sorted.sort_by(|a, b| b.cmp(a));
        assert_eq!(severities, sorted, "most severe first");
        // A caveat inside a clause highlights that clause's KQL stage.
        let kql = t.kql.as_deref().expect("translated");
        let distinct = caveats
            .iter()
            .find(|r| {
                r.sql_ranges
                    .iter()
                    .any(|s| sql[s.start..s.end].contains("DISTINCT"))
            })
            .expect("a COUNT(DISTINCT) caveat");
        let k = distinct.kql_range.expect("caveat has a KQL range");
        assert!(
            kql[k.start..k.end].contains("count_distinct(b)"),
            "{}",
            &kql[k.start..k.end]
        );
        // Mappings keep the KQL pipeline order.
        let kql_starts: Vec<usize> = mappings
            .iter()
            .map(|r| r.kql_range.expect("mapping has a KQL range").start)
            .collect();
        let mut ordered = kql_starts.clone();
        ordered.sort_unstable();
        assert_eq!(kql_starts, ordered);
        // Lines are 1-based and follow the SQL text.
        let filter = mappings
            .iter()
            .find(|r| r.kind == RowKind::Mapping(MappingKind::Filter))
            .expect("WHERE mapping");
        assert_eq!(filter.line(), 3);
        // count_distinct is exact: a note on line 1, not a warning.
        assert!(caveats.iter().any(|r| r.kind
            == RowKind::Caveat {
                kind: CaveatKind::CountDistinctExact,
                severity: Severity::Info,
            }
            && r.line() == 1));
    }

    /// Three renamed right-side join columns are one caveat line that lists
    /// each column and line, not three identical lines.
    #[test]
    fn repeated_caveats_group_into_one_row_listing_every_range() {
        let sql =
            "SELECT a.id, a.name, b.id, b.name, b.city\nFROM A AS a\nJOIN B AS b ON a.id = b.id";
        let t = translate_tsql(sql);
        let raw = t
            .caveats
            .iter()
            .filter(|c| c.kind == CaveatKind::JoinColumnsRenamed)
            .count();
        assert!(raw >= 2, "fixture should rename several columns: {t:?}");
        let (caveats, _) = build_rows(sql, &t);
        let renamed: Vec<&Row> = caveats
            .iter()
            .filter(|r| {
                matches!(
                    r.kind,
                    RowKind::Caveat {
                        kind: CaveatKind::JoinColumnsRenamed,
                        ..
                    }
                )
            })
            .collect();
        assert_eq!(renamed.len(), 1, "one line per caveat kind");
        let row = renamed[0];
        assert_eq!(row.sql_ranges.len(), raw);
        let starts: Vec<usize> = row.sql_ranges.iter().map(|r| r.start).collect();
        let mut sorted = starts.clone();
        sorted.sort_unstable();
        assert_eq!(starts, sorted, "ranges in source order");
        assert_eq!(row.sql_range(), row.sql_ranges[0]);
        assert_eq!(row.excerpts.len(), raw, "{:?}", row.excerpts);
        // No two caveat rows share a kind.
        let mut kinds: Vec<RowKind> = caveats.iter().map(|r| r.kind).collect();
        let total = kinds.len();
        kinds.dedup();
        assert_eq!(kinds.len(), total);
    }

    #[test]
    fn excerpts_collapse_whitespace_and_drop_repeats() {
        let row = Row {
            kind: RowKind::Caveat {
                kind: CaveatKind::LikeAsRegex,
                severity: Severity::Info,
            },
            sql_ranges: vec![Span { start: 0, end: 7 }, Span { start: 8, end: 15 }],
            kql_range: None,
            lines: vec![1],
            excerpts: Vec::new(),
            merged_top: false,
        };
        assert_eq!(
            excerpts_of("a  LIKE a  LIKE", &row.sql_ranges),
            vec!["a LIKE".to_string()]
        );
        // Rows carry their excerpts from the moment they are built.
        let sql = "SELECT a\nFROM T\nWHERE s  LIKE 'a_'";
        let (caveats, mappings) = build_rows(sql, &translate_tsql(sql));
        for row in caveats.iter().chain(&mappings) {
            assert_eq!(row.excerpts, excerpts_of(sql, &row.sql_ranges));
        }
        assert!(caveats.iter().any(|r| r.excerpts == ["s LIKE 'a_'"]));
    }

    #[test]
    fn line_labels_and_counts_pick_singular_or_plural_keys() {
        assert_eq!(lines_label(&[3]), ("sql_to_kql.list.line", "3".to_string()));
        assert_eq!(
            lines_label(&[3, 7]),
            ("sql_to_kql.list.lines", "3, 7".to_string())
        );
        assert_eq!(
            plural_key(1, "sql_to_kql.verdict.warning_count"),
            "sql_to_kql.verdict.warning_count_one"
        );
        assert_eq!(
            plural_key(3, "sql_to_kql.verdict.warning_count"),
            "sql_to_kql.verdict.warning_count"
        );
        assert_eq!(
            plural_key(1, "sql_to_kql.verdict.note_count"),
            "sql_to_kql.verdict.note_count_one"
        );
        for key in [
            "sql_to_kql.list.line",
            "sql_to_kql.list.lines",
            "sql_to_kql.verdict.warning_count_one",
            "sql_to_kql.verdict.warning_count",
            "sql_to_kql.verdict.note_count_one",
            "sql_to_kql.verdict.note_count",
            "sql_to_kql.mapping.sort_top",
            "sql_to_kql.mapping.limit_top",
        ] {
            assert!(sqlly_i18n::contains_key(key), "missing catalog entry {key}");
        }
    }

    /// The verdict line names the most severe caveat count once, instead of
    /// repeating the counts the Caveats and Mappings segments already show.
    #[test]
    fn the_verdict_detail_names_the_most_severe_caveats_only() {
        let mut model = TranslatorModel::new();
        model.set_sql("SELECT TOP 5 a FROM T WHERE s = 'x'");
        let (key, count) = model.verdict_detail().expect("a warning");
        assert_eq!(count, 1);
        assert_eq!(key, "sql_to_kql.verdict.warning_count_one");
        model.set_sql("SELECT a FROM T WHERE b = 1");
        assert_eq!(model.verdict(), Some(Verdict::Verified));
        assert_eq!(model.verdict_detail(), None);
        model.set_sql("SELECT a FROM T\nWHERE a IN (SELECT b FROM U)");
        assert_eq!(model.verdict_detail(), None, "blocked: the list says why");
    }

    /// ORDER BY with TOP is one `top N by` stage; both mapping rows name it.
    #[test]
    fn order_by_and_top_rows_share_the_top_stage_and_say_so() {
        let mut model = TranslatorModel::new();
        model.set_sql(EXAMPLE_SQL);
        let kql = model.kql().expect("translated").to_string();
        let rows: Vec<&Row> = model
            .mappings()
            .iter()
            .filter(|r| {
                matches!(
                    r.kind,
                    RowKind::Mapping(MappingKind::Sort | MappingKind::Limit)
                )
            })
            .collect();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r.merged_top));
        let k = rows[0].kql_range.expect("range");
        assert!(kql[k.start..k.end].starts_with("top 10 by"), "{kql}");
        let keys: Vec<&str> = rows.iter().map(|r| r.text_key()).collect();
        assert!(keys.contains(&"sql_to_kql.mapping.sort_top"));
        assert!(keys.contains(&"sql_to_kql.mapping.limit_top"));
    }

    #[test]
    fn the_list_follows_the_translation_until_the_user_picks_a_tab() {
        let mut model = TranslatorModel::new();
        model.set_sql("SELECT a FROM T WHERE b = 1");
        assert!(model.caveats().is_empty(), "{:?}", model.caveats());
        assert_eq!(model.tab(), ListTab::Mappings, "no caveats: show mappings");
        model.set_sql("SELECT a, COUNT(DISTINCT b) AS n FROM T GROUP BY a");
        assert!(!model.caveats().is_empty());
        assert_eq!(model.tab(), ListTab::Caveats, "caveats come first");
        model.select(0);
        model.set_tab(ListTab::Mappings);
        assert_eq!(
            model.selected(),
            None,
            "selection belonged to the other list"
        );
        assert_eq!(model.rows(), model.mappings());
        model.set_sql("SELECT a FROM T");
        model.set_sql("SELECT a, COUNT(DISTINCT b) AS n FROM T GROUP BY a");
        assert_eq!(model.tab(), ListTab::Mappings, "a picked tab sticks");
    }

    #[test]
    fn unsupported_sql_shows_reasons_and_no_kql() {
        let mut model = TranslatorModel::new();
        model.set_sql("SELECT a FROM T\nWHERE a IN (SELECT b FROM U)");
        assert_eq!(model.verdict(), Some(Verdict::Unsupported));
        assert_eq!(model.pane(), KqlPane::Unsupported);
        assert_eq!(model.kql(), None);
        assert_eq!(model.mapping_count(), 0);
        assert!(model.caveat_count() >= 1);
        assert!(model.rows().iter().all(|r| matches!(
            r.kind,
            RowKind::Caveat {
                severity: Severity::Error,
                kind: CaveatKind::Unsupported(_),
            }
        )));
    }

    #[test]
    fn blank_sql_is_the_empty_state() {
        let mut model = TranslatorModel::new();
        assert_eq!(model.pane(), KqlPane::Empty);
        model.set_sql("  \n\t");
        assert_eq!(model.pane(), KqlPane::Empty);
        assert_eq!(model.verdict(), None);
        assert!(model.rows().is_empty());
        assert_eq!(
            verdict_label_key(model.verdict()),
            "sql_to_kql.verdict.empty"
        );
    }

    #[test]
    fn selection_moves_clamps_and_survives_an_unrelated_edit() {
        let mut model = TranslatorModel::new();
        assert_eq!(model.move_selection(1), None, "nothing to select yet");
        model.set_sql(EXAMPLE_SQL);
        model.set_tab(ListTab::Mappings);
        let n = model.rows().len();
        assert!(n >= 3);
        assert_eq!(
            model.move_selection(-1).map(|_| model.selected()),
            Some(Some(n - 1))
        );
        model.move_selection(10);
        assert_eq!(model.selected(), Some(n - 1));
        model.move_selection(-100);
        assert_eq!(model.selected(), Some(0));
        assert!(model.select(n).is_none(), "out of range is ignored");
        assert_eq!(model.selected(), Some(0));

        // Select the WHERE mapping, then edit text after it: still selected.
        let where_ix = model
            .rows()
            .iter()
            .position(|r| r.kind == RowKind::Mapping(MappingKind::Filter))
            .expect("WHERE mapping");
        model.select(where_ix);
        let edited = format!("{EXAMPLE_SQL}\n");
        model.set_sql(&edited);
        assert_eq!(
            model.selected_row().map(|r| r.kind),
            Some(RowKind::Mapping(MappingKind::Filter))
        );
        // Clearing the SQL drops the selection.
        model.set_sql("");
        assert_eq!(model.selected(), None);
    }

    #[test]
    fn the_revision_moves_with_every_translation() {
        let mut model = TranslatorModel::new();
        let start = model.revision();
        model.set_sql("SELECT a FROM T");
        let first = model.revision();
        assert_ne!(first, start);
        model.select(0);
        model.set_tab(ListTab::Mappings);
        assert_eq!(model.revision(), first, "selection is not a translation");
        model.set_sql("SELECT b FROM T");
        assert_ne!(model.revision(), first);
    }

    /// The fixture the review flagged: `a.id, b.id` used to emit two output
    /// columns named `id`.
    #[test]
    fn duplicate_output_names_reach_the_list_as_one_note() {
        let sql = "SELECT a.id, b.id\nFROM A AS a\nJOIN B AS b ON a.id = b.id";
        let t = translate_tsql(sql);
        assert!(
            t.kql
                .as_deref()
                .is_some_and(|k| k.ends_with("project id, id1 = b_id"))
        );
        let (caveats, _) = build_rows(sql, &t);
        let renamed = caveats
            .iter()
            .find(|r| {
                matches!(
                    r.kind,
                    RowKind::Caveat {
                        kind: CaveatKind::OutputColumnRenamed,
                        severity: Severity::Info,
                    }
                )
            })
            .expect("a renamed-output note");
        assert_eq!(renamed.excerpts, ["b.id"]);
    }

    #[test]
    fn debounce_only_fires_the_latest_token() {
        let mut d = Debounce::default();
        let first = d.bump();
        let second = d.bump();
        assert!(!d.is_current(first));
        assert!(d.is_current(second));
        let mut model = TranslatorModel::new();
        let t = model.debounce.bump();
        assert!(model.debounce.is_current(t));
    }

    #[test]
    fn line_of_counts_newlines_before_the_offset() {
        assert_eq!(line_of("a\nb\nc", 0), 1);
        assert_eq!(line_of("a\nb\nc", 2), 2);
        assert_eq!(line_of("a\nb\nc", 4), 3);
        assert_eq!(line_of("a\nb", 99), 2, "clamped");
    }
}
