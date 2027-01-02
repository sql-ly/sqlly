//! The rules: their names, what they say, and how strict they are when a
//! style file does not say otherwise.

/// How a finding counts. The order is from mildest to strictest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    Info,
    Warning,
    Error,
}

impl Severity {
    pub fn id(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }

    /// `Some(None)` is `off`.
    pub fn parse_level(text: &str) -> Option<Option<Self>> {
        Some(match text {
            "off" => None,
            "info" => Some(Self::Info),
            "warning" => Some(Self::Warning),
            "error" => Some(Self::Error),
            _ => return None,
        })
    }
}

/// What a rule can offer to change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixKind {
    None,
    /// Cannot change what a statement returns; `--fix` applies it.
    Safe,
    /// May change results or depends on the schema; a person decides.
    Suggestion,
}

macro_rules! rules {
    ($($variant:ident, $id:literal, $level:expr, $fix:ident, $summary:literal;)*) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum Rule { $($variant,)* }

        impl Rule {
            pub const ALL: &'static [Rule] = &[$(Rule::$variant,)*];

            /// The name style files, suppressions and reports use. Never
            /// changes once released.
            pub fn id(self) -> &'static str {
                match self { $(Rule::$variant => $id,)* }
            }

            /// `None` is off.
            pub fn default_level(self) -> Option<Severity> {
                match self { $(Rule::$variant => $level,)* }
            }

            pub fn fix_kind(self) -> FixKind {
                match self { $(Rule::$variant => FixKind::$fix,)* }
            }

            /// What is wrong and what to do about it, in one English line.
            pub fn summary(self) -> &'static str {
                match self { $(Rule::$variant => $summary,)* }
            }
        }
    };
}

const INFO: Option<Severity> = Some(Severity::Info);
const WARNING: Option<Severity> = Some(Severity::Warning);
const ERROR: Option<Severity> = Some(Severity::Error);

rules! {
    Format, "format", ERROR, Safe,
        "Not laid out in the team style. Format the file.";
    SelectStar, "select-star", WARNING, Suggestion,
        "SELECT * returns whatever columns the table has that day. List the columns you need.";
    ImplicitJoin, "implicit-join", WARNING, None,
        "Tables joined with a comma hide the join condition. Write JOIN with ON.";
    JoinWithoutCondition, "join-without-condition", WARNING, None,
        "This JOIN has no ON or USING, so it pairs every row with every row. Add the condition or write CROSS JOIN.";
    JoinType, "join-type", None, Safe,
        "Write the kind of join: INNER JOIN instead of JOIN.";
    TableAlias, "table-alias", INFO, None,
        "This query reads several tables. Give each one an alias.";
    ExpressionAlias, "expression-alias", WARNING, None,
        "This calculated column has no name. Add AS and a name.";
    ColumnAliasAs, "column-alias-as", INFO, Safe,
        "Write AS before a column alias, so a missing comma is not read as one.";
    UnqualifiedColumn, "unqualified-column", INFO, Suggestion,
        "This query reads several tables. Say which one the column belongs to.";
    Naming, "naming", WARNING, None,
        "This name does not follow the team's naming rules.";
    NotEqual, "not-equal", INFO, Safe,
        "Use the team's not-equal operator.";
    NullComparison, "null-comparison", WARNING, Suggestion,
        "A comparison with NULL is never true. Use IS NULL or IS NOT NULL.";
    PositionalReference, "positional-reference", INFO, None,
        "A column number breaks silently when the select list changes. Name the column.";
    UnionDistinct, "union-distinct", None, None,
        "Plain UNION removes duplicate rows. Write UNION ALL, or UNION DISTINCT where the database accepts it.";
    LimitWithoutOrder, "limit-without-order", INFO, None,
        "Without ORDER BY the database may return any rows. Add ORDER BY.";
    NotInSubquery, "not-in-subquery", WARNING, None,
        "NOT IN returns no rows at all when the subquery returns a NULL. NOT EXISTS does not.";
    MissingWhere, "missing-where", ERROR, None,
        "Without WHERE this changes every row of the table.";
    NolockHint, "nolock-hint", WARNING, None,
        "NOLOCK can return rows twice, skip rows, or read changes that are rolled back.";
    PipeIsOr, "pipe-is-or", WARNING, None,
        "MySQL reads || as OR unless PIPES_AS_CONCAT is set. Use CONCAT() or OR.";
    EmptyStringIsNull, "empty-string-is-null", WARNING, None,
        "Oracle reads '' as NULL, so this comparison is never true. Use IS NULL or IS NOT NULL.";
    UngroupedColumn, "ungrouped-column", ERROR, Suggestion,
        "This column is neither grouped nor aggregated, so most databases reject the query.";
    UnknownTable, "unknown-table", ERROR, None,
        "The schema has no table or view with this name.";
    UnknownColumn, "unknown-column", ERROR, None,
        "The table has no column with this name.";
    AmbiguousColumn, "ambiguous-column", ERROR, None,
        "Several tables in this query have this column. Say which one you mean.";
    Suppression, "suppression", WARNING, None,
        "This lint comment switches nothing off. Name one or more rules after it.";
}

impl Rule {
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|r| r.id() == id)
    }

    /// Runs only when the tables and columns are known.
    pub fn needs_schema(self) -> bool {
        matches!(
            self,
            Self::UnknownTable | Self::UnknownColumn | Self::AmbiguousColumn
        )
    }

    /// The editor already marks these by its own live checks. Its GROUP BY
    /// check is not one of them: it only runs on scripts with an INSERT.
    pub fn checked_live_by_editor(self) -> bool {
        self.needs_schema()
    }

    pub(super) fn index(self) -> usize {
        self as usize
    }
}
