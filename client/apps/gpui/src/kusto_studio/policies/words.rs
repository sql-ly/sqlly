//! The policy core's answers as sentences.

use sqlly_kusto::policies::{
    Consequence, Field, FormProblem, Level, PolicyKind, Problem, Refused, Scope, Span, Stored,
    Unreadable,
};

use super::widgets::Tone;
use crate::localization::{count, format, text};

pub fn kind(kind: PolicyKind) -> String {
    text(match kind {
        PolicyKind::Retention => "kusto_studio.policies.retention_name",
        PolicyKind::Caching => "kusto_studio.policies.caching_name",
        PolicyKind::IngestionBatching => "kusto_studio.policies.batching_name",
        PolicyKind::StreamingIngestion => "kusto_studio.policies.streaming_name",
        PolicyKind::Update => "kusto_studio.policies.update_name",
        PolicyKind::RowLevelSecurity => "kusto_studio.policies.row_security_name",
        PolicyKind::RestrictedViewAccess => "kusto_studio.policies.restricted_view_name",
        PolicyKind::Partitioning => "kusto_studio.policies.partitioning_name",
        PolicyKind::RowOrder => "kusto_studio.policies.row_order_name",
        PolicyKind::Merge => "kusto_studio.policies.merge_name",
        PolicyKind::Sharding => "kusto_studio.policies.sharding_name",
        PolicyKind::Encoding => "kusto_studio.policies.encoding_name",
        PolicyKind::ExtentTagsRetention => "kusto_studio.policies.extent_tags_name",
        PolicyKind::AutoDelete => "kusto_studio.policies.auto_delete_name",
        PolicyKind::IngestionTime => "kusto_studio.policies.ingestion_time_name",
        PolicyKind::ManagedIdentity => "kusto_studio.policies.managed_identity_name",
        PolicyKind::QueryAcceleration => "kusto_studio.policies.query_acceleration_name",
        PolicyKind::Mirroring => "kusto_studio.policies.mirroring_name",
        PolicyKind::Callout => "kusto_studio.policies.callout_name",
        PolicyKind::Capacity => "kusto_studio.policies.capacity_name",
        PolicyKind::RequestClassification => "kusto_studio.policies.classification_name",
        PolicyKind::Sandbox => "kusto_studio.policies.sandbox_name",
        PolicyKind::QueryWeakConsistency => "kusto_studio.policies.weak_consistency_name",
    })
}

pub fn level(level: Level) -> String {
    text(match level {
        Level::Cluster => "kusto_studio.policies.level_cluster",
        Level::Database => "kusto_studio.policies.level_database",
        Level::Table => "kusto_studio.policies.level_table",
        Level::MaterializedView => "kusto_studio.policies.level_view",
        Level::ExternalTable => "kusto_studio.policies.level_external_table",
        Level::Column => "kusto_studio.policies.level_column",
    })
}

/// The level, and the name where there is one.
pub fn scope(scope: &Scope) -> String {
    let name = scope.display_name();
    if name.is_empty() {
        level(scope.level())
    } else {
        format!("{} {name}", level(scope.level()))
    }
}

pub fn span(span: Span) -> String {
    if span.is_unlimited() {
        text("kusto_studio.policies.no_limit_value")
    } else {
        span.kql()
    }
}

pub fn unreadable(why: &Unreadable) -> String {
    let (key, server) = match why {
        Unreadable::Denied(m) => ("kusto_studio.policies.unread_denied", m.as_str()),
        Unreadable::Unsupported(m) => ("kusto_studio.policies.unread_unsupported", m.as_str()),
        Unreadable::Failed(m) => ("kusto_studio.policies.unread_failed", m.as_str()),
        Unreadable::NotUnderstood => ("kusto_studio.policies.unread_not_understood", ""),
        Unreadable::Truncated => ("kusto_studio.policies.unread_cut_short", ""),
    };
    let server = server.trim();
    if server.is_empty() {
        text(key)
    } else {
        format!("{} {server}", text(key))
    }
}

/// The value on one line.
pub fn summary(kind: PolicyKind, stored: &Stored) -> String {
    let period = match kind {
        PolicyKind::Retention => stored.period("SoftDeletePeriod"),
        PolicyKind::Caching => stored.period("DataHotSpan"),
        _ => None,
    };
    if let Some(period) = period {
        return span(period);
    }
    const SHOWN: usize = 120;
    let flat = stored.text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut short: String = flat.chars().take(SHOWN).collect();
    if short.len() < flat.len() {
        short.push('…');
    }
    short
}

pub fn consequence(consequence: Consequence) -> (Tone, String) {
    use Consequence as C;
    let periods =
        |key: &str, from: Span, to: Span| format(key, &[("from", span(from)), ("to", span(to))]);
    let counted = |key: &str, n: usize| format(key, &[("count", count(n))]);
    let sentence = match consequence {
        C::ReplacesAll => text("kusto_studio.policies.replaces_all_note"),
        C::KeepsRest => text("kusto_studio.policies.keeps_rest_note"),
        C::AddsToList => text("kusto_studio.policies.adds_to_list_note"),
        C::FallsBack => text("kusto_studio.policies.falls_back_note"),
        C::ReachesTables => text("kusto_studio.policies.reaches_tables_note"),
        C::ReachesCluster => text("kusto_studio.policies.reaches_cluster_note"),
        C::RetentionShorter { from, to } => {
            periods("kusto_studio.policies.retention_shorter_note", from, to)
        }
        C::RetentionLonger => text("kusto_studio.policies.retention_longer_note"),
        C::RetentionNothingKept => text("kusto_studio.policies.retention_nothing_note"),
        C::RetentionUnclear => text("kusto_studio.policies.retention_unclear_note"),
        C::RecoveryOff => text("kusto_studio.policies.recovery_off_note"),
        C::RecoverySpreads => text("kusto_studio.policies.recovery_spreads_note"),
        C::CacheSmaller { from, to } => {
            periods("kusto_studio.policies.cache_smaller_note", from, to)
        }
        C::CacheLarger { from, to } => periods("kusto_studio.policies.cache_larger_note", from, to),
        C::CacheUnclear => text("kusto_studio.policies.cache_unclear_note"),
        C::RowsHidden => text("kusto_studio.policies.rows_hidden_note"),
        C::RowsShown => text("kusto_studio.policies.rows_shown_note"),
        C::ViewRestricted => text("kusto_studio.policies.view_restricted_note"),
        C::ViewOpened => text("kusto_studio.policies.view_opened_note"),
        C::UpdatesRemoved(n) => counted("kusto_studio.policies.updates_removed_note", n),
        C::UpdateCanBlock => text("kusto_studio.policies.update_can_block_note"),
        C::UpdateNotTransactional => text("kusto_studio.policies.update_not_transactional_note"),
        C::UpdateDuplicates => text("kusto_studio.policies.update_duplicates_note"),
        C::TableWillBeDropped {
            even_with_data: true,
        } => text("kusto_studio.policies.table_dropped_with_data_note"),
        C::TableWillBeDropped {
            even_with_data: false,
        } => text("kusto_studio.policies.table_dropped_empty_note"),
        C::CalloutsRemoved(n) => counted("kusto_studio.policies.callouts_removed_note", n),
        C::CalloutsWidened => text("kusto_studio.policies.callouts_widened_note"),
        C::IdentitiesRemoved(n) => counted("kusto_studio.policies.identities_removed_note", n),
        C::TagsRemoved => text("kusto_studio.policies.tags_removed_note"),
        C::StreamingOff => text("kusto_studio.policies.streaming_off_note"),
        C::BatchingFast => text("kusto_studio.policies.batching_fast_note"),
        C::PartitioningWork => text("kusto_studio.policies.partitioning_work_note"),
        C::NewDataOnly => text("kusto_studio.policies.new_data_only_note"),
        C::AskSupport => text("kusto_studio.policies.ask_support_note"),
        C::SharedCapacity => text("kusto_studio.policies.shared_capacity_note"),
        C::ClassifiesRequests => text("kusto_studio.policies.classifies_requests_note"),
    };
    let tone = if consequence.is_danger() {
        Tone::Bad
    } else if matches!(
        consequence,
        C::KeepsRest | C::AddsToList | C::NewDataOnly | C::RetentionLonger
    ) {
        Tone::Info
    } else {
        Tone::Warn
    };
    (tone, sentence)
}

pub fn problem(problem: &Problem) -> String {
    let property = |key: &str, name: &str| format(key, &[("property", name)]);
    match problem {
        Problem::NotJson(error) => {
            format("kusto_studio.policies.not_json_error", &[("error", error)])
        }
        Problem::NeedsObject => text("kusto_studio.policies.needs_object_error"),
        Problem::NeedsList => text("kusto_studio.policies.needs_list_error"),
        Problem::Missing(name) => property("kusto_studio.policies.missing_property_error", name),
        Problem::WrongType { property, expected } => format(
            "kusto_studio.policies.wrong_type_error",
            &[("property", property), ("example", expected)],
        ),
        Problem::OutOfRange {
            property,
            low,
            high,
        } => format(
            "kusto_studio.policies.out_of_range_error",
            &[("property", property), ("low", low), ("high", high)],
        ),
        Problem::NotAllowed { property, allowed } => format(
            "kusto_studio.policies.not_allowed_error",
            &[("property", property), ("allowed", allowed)],
        ),
        Problem::UnknownProperty(name) => {
            property("kusto_studio.policies.unknown_property_warning", name)
        }
        Problem::ZeroRetentionOnDatabase => {
            text("kusto_studio.policies.zero_retention_database_error")
        }
        Problem::TagPrefix(prefix) => format(
            "kusto_studio.policies.tag_prefix_error",
            &[("prefix", prefix)],
        ),
        Problem::TooManyPartitionKeys => text("kusto_studio.policies.partition_keys_error"),
    }
}

pub fn form_problem(problem: &FormProblem) -> String {
    let about = |key: &str, of: Field| format(key, &[("field", field(of))]);
    match problem {
        FormProblem::BadSpan(of) => about("kusto_studio.policies.bad_span_error", *of),
        FormProblem::BadNumber(of) => about("kusto_studio.policies.bad_number_error", *of),
        FormProblem::BadDate(of) => about("kusto_studio.policies.bad_date_error", *of),
        FormProblem::DateInPast => text("kusto_studio.policies.date_in_past_error"),
        FormProblem::BadWindow(line) => {
            format("kusto_studio.policies.bad_window_error", &[("line", line)])
        }
        FormProblem::WindowsNotRead => text("kusto_studio.policies.windows_not_read_error"),
        FormProblem::BadSortKeys => text("kusto_studio.policies.bad_sort_keys_error"),
        FormProblem::EmptyQuery => text("kusto_studio.policies.empty_query_error"),
        FormProblem::BadChoice => text("kusto_studio.policies.bad_choice_error"),
        FormProblem::ZeroNeedsRecoveryOff => {
            text("kusto_studio.policies.zero_needs_recovery_off_error")
        }
        FormProblem::Document(inner) => self::problem(inner),
    }
}

pub fn field(field: Field) -> String {
    text(match field {
        Field::SoftDelete => "kusto_studio.policies.soft_delete_label",
        Field::Recoverable => "kusto_studio.policies.recoverable_label",
        Field::HotSpan => "kusto_studio.policies.hot_span_label",
        Field::HotWindows => "kusto_studio.policies.hot_windows_label",
        Field::BatchTime => "kusto_studio.policies.batch_time_label",
        Field::BatchItems => "kusto_studio.policies.batch_items_label",
        Field::BatchMegabytes => "kusto_studio.policies.batch_size_label",
        Field::StreamingOn => "kusto_studio.policies.streaming_on_label",
        Field::StreamingRate => "kusto_studio.policies.streaming_rate_label",
        Field::RowSecurityOn => "kusto_studio.policies.row_security_on_label",
        Field::RowSecurityQuery => "kusto_studio.policies.row_security_query_label",
        Field::RestrictView => "kusto_studio.policies.restrict_view_label",
        Field::RecordIngestionTime => "kusto_studio.policies.record_ingestion_time_label",
        Field::ExpiryDate => "kusto_studio.policies.expiry_date_label",
        Field::DropWithData => "kusto_studio.policies.drop_with_data_label",
        Field::SortKeys => "kusto_studio.policies.sort_keys_label",
        Field::EncodingProfile => "kusto_studio.policies.encoding_profile_label",
        Field::Json => "kusto_studio.policies.json_label",
    })
}

pub fn refused(refused: Refused) -> String {
    text(match refused {
        Refused::CurrentUnknown => "kusto_studio.policies.current_unknown_error",
        Refused::NotOffered => "kusto_studio.policies.not_offered_error",
    })
}
