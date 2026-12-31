//! Failed ingestions: what went wrong, whether trying again can help, and
//! what to do first.
//!
//! <https://learn.microsoft.com/kusto/management/ingestion-failures>,
//! <https://learn.microsoft.com/azure/data-explorer/error-codes>

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};

use crate::RawTable;
use crate::text::{entity, string_literal};

/// Whether loading the same data again can work.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FailureKind {
    /// It fails again until something is changed.
    Permanent,
    /// It may work the next time.
    Transient,
    /// The cluster did not say, and the code is not a documented one.
    Unknown,
}

/// The first thing to do about a code.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Advice {
    FixRecords,
    FixFormat,
    FixMapping,
    FixTarget,
    FixProperties,
    FixSource,
    GrantStorageAccess,
    GrantDatabaseAccess,
    SplitFile,
    FixUpdatePolicy,
    /// The policy's query or target failed for a passing reason.
    RetryUpdatePolicy,
    Retry,
    SlowDown,
    /// The service already tried many times; find out why it kept failing.
    RetryLater,
    /// The same file was queued twice: nothing was lost.
    NothingLost,
    ReadDetails,
}

/// Every documented code: `(code, transient, advice)`.
const CODES: &[(&str, bool, Advice)] = &[
    ("Stream_WrongNumberOfFields", false, Advice::FixRecords),
    ("Stream_ClosingQuoteMissing", false, Advice::FixRecords),
    ("BadRequest_InvalidBlob", false, Advice::FixSource),
    ("BadRequest_EmptyArchive", false, Advice::FixSource),
    ("BadRequest_InvalidArchive", false, Advice::FixSource),
    ("BadRequest_InvalidMapping", false, Advice::FixMapping),
    (
        "BadRequest_InvalidMappingReference",
        false,
        Advice::FixMapping,
    ),
    ("BadRequest_FormatNotSupported", false, Advice::FixFormat),
    ("BadRequest_InconsistentMapping", false, Advice::FixMapping),
    (
        "BadRequest_UnexpectedCharacterInInputStream",
        false,
        Advice::FixRecords,
    ),
    ("BadRequest_EmptyBlob", false, Advice::FixSource),
    (
        "BadRequest_NoRecordsOrWrongFormat",
        false,
        Advice::FixFormat,
    ),
    ("BadRequest_EmptyBlobUri", false, Advice::FixSource),
    ("BadRequest_DuplicateMapping", false, Advice::FixMapping),
    (
        "BadRequest_InvalidOrEmptyTableName",
        false,
        Advice::FixTarget,
    ),
    ("BadRequest_EmptyDatabaseName", false, Advice::FixTarget),
    (
        "BadRequest_EmptyMappingReference",
        false,
        Advice::FixMapping,
    ),
    ("Download_BadRequest", false, Advice::FixSource),
    // Spelled this way in the documentation; the other spelling is accepted
    // in case the service has it right.
    (
        "BadRequest_MissingMappingtFailure",
        false,
        Advice::FixMapping,
    ),
    (
        "BadRequest_MissingMappingFailure",
        false,
        Advice::FixMapping,
    ),
    ("Stream_NoDataToIngest", false, Advice::FixFormat),
    (
        "Stream_DynamicPropertyBagTooLarge",
        false,
        Advice::FixRecords,
    ),
    ("General_BadRequest", false, Advice::ReadDetails),
    ("BadRequest_CorruptedMessage", false, Advice::ReadDetails),
    ("BadRequest_SyntaxError", false, Advice::ReadDetails),
    (
        "BadRequest_ZeroRetentionPolicyWithNoUpdatePolicy",
        false,
        Advice::FixTarget,
    ),
    (
        "BadRequest_CreationTimeEarlierThanSoftDeletePeriod",
        false,
        Advice::FixProperties,
    ),
    ("BadRequest_NotSupported", false, Advice::ReadDetails),
    ("Download_SourceNotFound", false, Advice::FixSource),
    ("BadRequest_EntityNameIsNotValid", false, Advice::FixTarget),
    (
        "BadRequest_MalformedIngestionProperty",
        false,
        Advice::FixProperties,
    ),
    (
        "BadRequest_IngestionPropertyNotSupportedInThisContext",
        false,
        Advice::FixProperties,
    ),
    (
        "BadRequest_NonMultiDatabaseDataConnection",
        false,
        Advice::FixProperties,
    ),
    ("BadRequest_InvalidBlobUri", false, Advice::FixSource),
    (
        "BadRequest_DataCapacityLimitReached",
        false,
        Advice::FixSource,
    ),
    (
        "BadRequest_InvalidManagedIdentity",
        false,
        Advice::GrantStorageAccess,
    ),
    (
        "Download_AccessConditionNotSatisfied",
        false,
        Advice::FixSource,
    ),
    ("Download_Forbidden", false, Advice::GrantStorageAccess),
    ("Download_AccountNotFound", false, Advice::FixSource),
    (
        "BadRequest_TableAccessDenied",
        false,
        Advice::GrantDatabaseAccess,
    ),
    (
        "BadRequest_DatabaseAccessDenied",
        false,
        Advice::GrantDatabaseAccess,
    ),
    (
        "BadRequest_InvalidAuthentication",
        false,
        Advice::GrantStorageAccess,
    ),
    ("Download_NotTransient", false, Advice::ReadDetails),
    ("Download_UnknownError", true, Advice::Retry),
    (
        "Download_TransientNameResolutionFailure",
        true,
        Advice::Retry,
    ),
    (
        "BadRequest_MappingReferenceWasNotFound",
        false,
        Advice::FixMapping,
    ),
    ("BadRequest_DatabaseNotExist", false, Advice::FixTarget),
    ("BadRequest_TableNotExist", false, Advice::FixTarget),
    ("BadRequest_EntityNotFound", false, Advice::FixTarget),
    ("Stream_InputStreamTooLarge", false, Advice::SplitFile),
    ("BadRequest_FileTooLarge", false, Advice::SplitFile),
    ("General_InternalServerError", true, Advice::Retry),
    ("General_TransientSchemaMismatch", true, Advice::Retry),
    ("Timeout", true, Advice::Retry),
    ("OutOfMemory", true, Advice::SplitFile),
    (
        "ServiceUnavailable_StreamingIngestionDatabaseUnderMaintenance",
        true,
        Advice::Retry,
    ),
    (
        "ServiceUnavailable_StreamingIngestionMaintenanceModeWriteProtected",
        true,
        Advice::Retry,
    ),
    (
        "ServiceUnavailable_StreamingIngestionMetadataUnavailable",
        true,
        Advice::Retry,
    ),
    ("Schema_PermanentUpdateFailure", false, Advice::FixTarget),
    (
        "UpdatePolicy_QuerySchemaDoesNotMatchTableSchema",
        false,
        Advice::FixUpdatePolicy,
    ),
    (
        "UpdatePolicy_FailedDescendantTransaction",
        true,
        Advice::RetryUpdatePolicy,
    ),
    (
        "UpdatePolicy_IngestionError",
        true,
        Advice::RetryUpdatePolicy,
    ),
    ("UpdatePolicy_UnknownError", true, Advice::RetryUpdatePolicy),
    (
        "UpdatePolicy_Cyclic_Update_Not_Allowed",
        false,
        Advice::FixUpdatePolicy,
    ),
    ("UpdatePolicy_BadRequest", false, Advice::FixUpdatePolicy),
    (
        "BadRequest_InvalidKustoIdentityToken",
        false,
        Advice::GrantDatabaseAccess,
    ),
    ("Forbidden", false, Advice::GrantDatabaseAccess),
    ("General_ThrottledIngestion", true, Advice::SlowDown),
    // Documented as permanent, because the service has stopped trying.
    ("General_RetryAttemptsExceeded", false, Advice::RetryLater),
    (
        "BlobAlreadyReceived_BlobAlreadyFoundInBatch",
        false,
        Advice::NothingLost,
    ),
    ("Unknown", true, Advice::Retry),
];

/// What the documentation says about `code`; `None` for an undocumented one.
pub fn documented(code: &str) -> Option<(FailureKind, Advice)> {
    CODES
        .iter()
        .find(|(name, ..)| name.eq_ignore_ascii_case(code.trim()))
        .map(|(_, transient, advice)| {
            let kind = if *transient {
                FailureKind::Transient
            } else {
                FailureKind::Permanent
            };
            (kind, *advice)
        })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub table: String,
    pub code: String,
    pub kind: FailureKind,
    pub at: Option<DateTime<Utc>>,
    pub details: String,
    pub source: String,
    pub operation_id: String,
    pub from_update_policy: Option<bool>,
}

/// Failures with one code, over all tables they touched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Group {
    pub code: String,
    pub kind: FailureKind,
    pub advice: Advice,
    pub count: usize,
    pub tables: Vec<String>,
    pub first: Option<DateTime<Utc>>,
    pub last: Option<DateTime<Utc>>,
    /// The latest failure's own message.
    pub example: String,
    pub from_update_policy: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Failures {
    /// Permanent first, then by count.
    pub groups: Vec<Group>,
    pub total: usize,
    /// The answer was cut short: every count is a lower bound.
    pub truncated: bool,
}

/// The last `hours` hours of a database's failures.
pub fn list_command(database: &str, hours: u32) -> String {
    format!(
        ".show ingestion failures\n| where Database == {} and FailedOn > ago({hours}h)\n| order by FailedOn desc",
        string_literal(database)
    )
}

/// The single failures behind a group.
pub fn detail_command(database: &str, code: &str, hours: u32) -> String {
    format!(
        ".show ingestion failures\n| where Database == {} and FailedOn > ago({hours}h) and ErrorCode == {}\n| project FailedOn, Table, FailureKind, ShouldRetry, IngestionSourcePath, Details, OperationId, OriginatesFromUpdatePolicy\n| order by FailedOn desc",
        string_literal(database),
        string_literal(code)
    )
}

/// What to look at for a kind of problem, as a script to run.
pub fn inspect_command(advice: Advice, table: &str) -> Option<String> {
    let table = entity(table);
    Some(match advice {
        Advice::FixMapping => format!(".show table {table} ingestion mappings"),
        Advice::FixUpdatePolicy | Advice::RetryUpdatePolicy => {
            format!(".show table {table} policy update")
        }
        Advice::FixTarget | Advice::FixRecords => format!(".show table {table} cslschema"),
        Advice::GrantDatabaseAccess => format!(".show table {table} principals"),
        Advice::SlowDown => ".show capacity | where Resource == 'Ingestions'".to_string(),
        _ => return None,
    })
}

/// `None` when the answer has no error codes, so nothing can be said.
pub fn read(table: &RawTable) -> Option<Vec<Failure>> {
    table.column(&["ErrorCode"])?;
    Some(
        (0..table.rows.len())
            .map(|row| {
                let text = |names: &[&str]| table.text(row, names).unwrap_or_default();
                let code = text(&["ErrorCode"]);
                let kind = match text(&["FailureKind", "FailureStatus"])
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "permanent" => FailureKind::Permanent,
                    "transient" => FailureKind::Transient,
                    _ => match table.boolean(row, &["ShouldRetry"]) {
                        Some(true) => FailureKind::Transient,
                        Some(false) => FailureKind::Permanent,
                        None => documented(&code).map_or(FailureKind::Unknown, |(kind, _)| kind),
                    },
                };
                Failure {
                    table: text(&["Table"]),
                    code,
                    kind,
                    at: table.time(row, &["FailedOn"]),
                    details: hide_signatures(&text(&["Details"])),
                    source: hide_signatures(&text(&["IngestionSourcePath"])),
                    operation_id: text(&["OperationId"]),
                    from_update_policy: table.boolean(row, &["OriginatesFromUpdatePolicy"]),
                }
            })
            .collect(),
    )
}

/// A path without what follows `?` or `;` in an address: the service hides
/// signatures itself, and this makes sure none is shown.
fn hide_signatures(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("https://") {
        let address = &rest[start..];
        let end = address
            .find(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '<' | '>'))
            .unwrap_or(address.len());
        let shown = address[..end].find(['?', ';']).unwrap_or(end);
        out.push_str(&rest[..start]);
        out.push_str(&address[..shown]);
        if shown < end {
            out.push('…');
        }
        rest = &address[end..];
    }
    out.push_str(rest);
    out
}

impl Failures {
    pub fn count_of(&self, kind: FailureKind) -> usize {
        self.groups
            .iter()
            .filter(|group| group.kind == kind)
            .map(|group| group.count)
            .sum()
    }
}

pub fn group(failures: &[Failure], truncated: bool) -> Failures {
    let mut groups: BTreeMap<(FailureKind, &str), Vec<&Failure>> = BTreeMap::new();
    for failure in failures {
        groups
            .entry((failure.kind, failure.code.as_str()))
            .or_default()
            .push(failure);
    }
    let mut groups: Vec<Group> = groups
        .into_iter()
        .map(|((kind, code), failures)| {
            let mut tables: Vec<String> = failures.iter().map(|f| f.table.clone()).collect();
            tables.sort();
            tables.dedup();
            let latest = failures.iter().max_by_key(|f| f.at);
            Group {
                code: code.to_string(),
                kind,
                advice: documented(code).map_or(
                    if kind == FailureKind::Transient {
                        Advice::Retry
                    } else {
                        Advice::ReadDetails
                    },
                    |(_, advice)| advice,
                ),
                count: failures.len(),
                tables,
                first: failures.iter().filter_map(|f| f.at).min(),
                last: failures.iter().filter_map(|f| f.at).max(),
                example: latest.map(|f| f.details.clone()).unwrap_or_default(),
                from_update_policy: failures.iter().any(|f| f.from_update_policy == Some(true)),
            }
        })
        .collect();
    groups.sort_by(|a, b| {
        (a.kind, std::cmp::Reverse(a.count), &a.code).cmp(&(
            b.kind,
            std::cmp::Reverse(b.count),
            &b.code,
        ))
    });
    Failures {
        groups,
        total: failures.len(),
        truncated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const COLUMNS: &[&str] = &[
        "Table",
        "ErrorCode",
        "FailureKind",
        "FailedOn",
        "Details",
        "IngestionSourcePath",
        "ShouldRetry",
        "OriginatesFromUpdatePolicy",
    ];

    #[test]
    fn codes_are_listed_once() {
        for (at, (code, ..)) in CODES.iter().enumerate() {
            assert!(
                !CODES[..at].iter().any(|(other, ..)| other == code),
                "{code}"
            );
        }
        assert_eq!(
            documented("forbidden"),
            Some((FailureKind::Permanent, Advice::GrantDatabaseAccess))
        );
        assert_eq!(documented("Brand_New"), None);
    }

    #[test]
    fn failures_group_by_kind_and_code() {
        let table = RawTable::from_text(
            COLUMNS,
            &[
                &[
                    "A",
                    "Timeout",
                    "Transient",
                    "2026-12-24T01:00:00Z",
                    "slow",
                    "",
                    "1",
                    "0",
                ],
                &[
                    "B",
                    "BadRequest_EmptyBlob",
                    "Permanent",
                    "2026-12-24T02:00:00Z",
                    "old",
                    "",
                    "0",
                    "0",
                ],
                &[
                    "A",
                    "BadRequest_EmptyBlob",
                    "Permanent",
                    "2026-12-24T03:00:00Z",
                    "new",
                    "",
                    "0",
                    "1",
                ],
                &["A", "Brand_New", "", "", "?", "", "", ""],
            ],
        );
        let failures = group(&read(&table).unwrap(), false);
        assert_eq!(failures.total, 4);
        // The cards add up only when the unknown kind has one too.
        let counts = [
            FailureKind::Permanent,
            FailureKind::Transient,
            FailureKind::Unknown,
        ]
        .map(|kind| failures.count_of(kind));
        assert_eq!(counts, [2, 1, 1]);
        let first = &failures.groups[0];
        assert_eq!(
            (first.code.as_str(), first.count),
            ("BadRequest_EmptyBlob", 2)
        );
        assert_eq!(first.tables, ["A", "B"]);
        assert_eq!(first.example, "new");
        assert!(first.from_update_policy);
        assert_eq!(failures.groups[1].advice, Advice::Retry);
        assert_eq!(failures.groups[2].kind, FailureKind::Unknown);
        assert_eq!(failures.groups[2].advice, Advice::ReadDetails);
    }

    #[test]
    fn the_cluster_outranks_the_documentation() {
        let table = RawTable::from_text(
            &["ErrorCode", "ShouldRetry"],
            &[&["Timeout", "false"], &["Timeout", ""]],
        );
        let failures = read(&table).unwrap();
        assert_eq!(failures[0].kind, FailureKind::Permanent);
        assert_eq!(failures[1].kind, FailureKind::Transient);
        assert_eq!(read(&RawTable::from_text(&["Other"], &[&["x"]])), None);
        assert_eq!(read(&RawTable::from_text(COLUMNS, &[])), Some(Vec::new()));
    }

    #[test]
    fn signatures_never_show() {
        assert_eq!(
            hide_signatures("from 'https://a/b.csv?sig=SECRET' and https://c/d;KEY end"),
            "from 'https://a/b.csv…' and https://c/d… end"
        );
        assert_eq!(hide_signatures("plain"), "plain");
    }

    #[test]
    fn names_are_quoted() {
        assert!(detail_command("d'b", "x'y", 24).contains(r"'d\'b'"));
        assert!(detail_command("d'b", "x'y", 24).contains(r"'x\'y'"));
        assert_eq!(
            inspect_command(Advice::FixMapping, "a'b").unwrap(),
            r".show table ['a\'b'] ingestion mappings"
        );
        assert_eq!(inspect_command(Advice::Retry, "T"), None);
    }
}
