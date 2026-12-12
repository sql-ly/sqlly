//! The translator's public result types.

/// Byte range in the SQL or KQL text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

impl Span {
    pub(super) fn new(start: usize, end: usize) -> Self {
        Span { start, end }
    }
    pub(super) fn to(self, other: Span) -> Span {
        Span::new(self.start, other.end.max(self.start))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Translated with no caveat above `Info`.
    Verified,
    TranslatedWithCaveats,
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Info,
    Warning,
    /// The construct blocks translation.
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UnsupportedKind {
    /// Not parseable as the supported `SELECT` subset.
    Syntax,
    Subquery,
    WindowFunction,
    CommonTableExpression,
    SetOperation,
    DataModification,
    SchemaDefinition,
    Procedure,
    Variable,
    MultipleStatements,
    CrossJoinOrApply,
    ImplicitJoin,
    /// A join condition that is not `left.col = right.col [AND …]`.
    JoinCondition,
    Function,
    DataType,
    TopPercentOrTies,
    Offset,
    TableHint,
    QueryHint,
    ForClause,
    Pivot,
    MissingFrom,
    /// A column outside `GROUP BY` used in an aggregated query.
    NonGroupedColumn,
    /// Comparison with `NULL` via `=`/`<>`/`IN` (always unknown in SQL); use `IS NULL`.
    NullComparison,
    /// `LIKE` with a non-literal pattern or an `ESCAPE` clause.
    LikePattern,
    UnknownTable,
    TooComplex,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CaveatKind {
    Unsupported(UnsupportedKind),
    /// String equality/`IN`/`LIKE` emitted case-insensitive (`=~`, `in~`,
    /// `contains`), matching SQL Server's usual case-insensitive collation.
    CaseInsensitiveComparison,
    /// `<`/`>` on strings is ordinal and case-sensitive in KQL.
    StringOrderingCaseSensitive,
    /// Negated predicates: SQL's three-valued logic and KQL null handling can
    /// differ for rows with nulls.
    ThreeValuedLogic,
    /// KQL strings are never null (empty instead); `isnull` on a string column is always false.
    NullVsEmptyString,
    /// A bare `NULL` had to be given a KQL type.
    TypedNull,
    /// A date-shaped string literal compared by order was emitted as `datetime(…)`.
    DateLiteral,
    /// Join emitted with an explicit `kind=` (KQL's default is `innerunique`,
    /// which de-duplicates left keys).
    ExplicitJoinKind,
    /// Right-side join columns were renamed (`alias_col`) to avoid KQL's
    /// automatic `col1` renaming.
    JoinColumnsRenamed,
    /// `SELECT *` over a join: duplicate column names get KQL suffixes.
    JoinSelectStar,
    /// `COUNT(DISTINCT …)` became the exact `count_distinct()`; `dcount()`
    /// is the faster, approximate alternative.
    CountDistinctExact,
    /// `AVG` of integers returns `real` in KQL (SQL truncates to integer).
    AvgReturnsReal,
    /// SQL `ORDER BY` without direction is ascending; emitted explicitly.
    SortDirectionDefaulted,
    /// `TOP`/`LIMIT` without `ORDER BY`: rows are arbitrary.
    TopWithoutOrder,
    /// `GETDATE()` is server-local time; `now()` is UTC.
    LocalTimeIsUtc,
    /// `LEN` ignores trailing spaces; `strlen` counts them.
    LenTrailingSpaces,
    /// `coalesce` also skips empty strings.
    CoalesceSkipsEmptyStrings,
    /// `CONVERT` style argument ignored.
    ConvertStyleIgnored,
    /// `LIKE` pattern emitted as a case-insensitive regular expression.
    LikeAsRegex,
    /// Schema qualifier dropped from a table name.
    SchemaQualifierDropped,
    /// A database (or server) qualifier was dropped: the KQL reads the table
    /// from the current database instead.
    DatabaseQualifierDropped,
    /// Columns compared, joined, grouped, de-duplicated or sorted with no
    /// visible type: KQL treats them case-sensitively, which differs from a
    /// case-insensitive SQL collation when they hold text.
    CaseSensitiveColumnMatch,
    /// Two output columns shared a name; the later one got a numeric suffix.
    OutputColumnRenamed,
    /// `datetimeoffset` became `datetime`, which keeps no time zone offset.
    TimeZoneOffsetDropped,
}

impl CaveatKind {
    pub fn severity(self) -> Severity {
        use CaveatKind::*;
        match self {
            Unsupported(_) => Severity::Error,
            StringOrderingCaseSensitive
            | TypedNull
            | JoinSelectStar
            | TopWithoutOrder
            | LocalTimeIsUtc
            | ConvertStyleIgnored
            | DatabaseQualifierDropped
            | TimeZoneOffsetDropped => Severity::Warning,
            CaseInsensitiveComparison
            | ThreeValuedLogic
            | NullVsEmptyString
            | DateLiteral
            | ExplicitJoinKind
            | JoinColumnsRenamed
            | AvgReturnsReal
            | SortDirectionDefaulted
            | LenTrailingSpaces
            | CoalesceSkipsEmptyStrings
            | LikeAsRegex
            | SchemaQualifierDropped
            | CountDistinctExact
            | CaseSensitiveColumnMatch
            | OutputColumnRenamed => Severity::Info,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caveat {
    pub kind: CaveatKind,
    pub severity: Severity,
    pub sql_range: Span,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MappingKind {
    Source,
    Join,
    Filter,
    Aggregate,
    Having,
    Project,
    Distinct,
    Sort,
    Limit,
}

/// A SQL clause and the KQL stage generated from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mapping {
    pub sql_range: Span,
    pub kql_range: Span,
    pub kind: MappingKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Translation {
    /// `None` exactly when `verdict` is `Unsupported`.
    pub kql: Option<String>,
    pub verdict: Verdict,
    pub mappings: Vec<Mapping>,
    pub caveats: Vec<Caveat>,
}
