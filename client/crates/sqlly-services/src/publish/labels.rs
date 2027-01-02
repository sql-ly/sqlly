//! The words a published page prints around the data. Like
//! [`crate::report::ReportLabels`], the caller resolves them through its own
//! localization layer; the defaults are the English catalog values.

macro_rules! labels {
    ($($field:ident => $key:literal, $english:literal;)*) => {
        #[derive(Debug, Clone, PartialEq, Eq)]
        pub struct PublishLabels {
            $(pub $field: String,)*
        }

        impl Default for PublishLabels {
            fn default() -> Self {
                Self { $($field: $english.to_string(),)* }
            }
        }

        impl PublishLabels {
            /// Catalog key and English text of every label.
            pub const ALL: &'static [(&'static str, &'static str)] = &[$(($key, $english),)*];

            /// Each label from `lookup`, in English where it knows none.
            pub fn resolve(lookup: impl Fn(&str) -> Option<String>) -> Self {
                Self {
                    $($field: lookup($key)
                        .filter(|t| !t.trim().is_empty())
                        .unwrap_or_else(|| $english.to_string()),)*
                }
            }
        }
    };
}

labels! {
    data_from => "workbench.publish.page.data_from", "Data from {time}";
    data_age_unknown => "workbench.publish.page.data_age_unknown", "The age of this data is not known";
    age_minutes => "workbench.publish.page.age_minutes", "{count} min old";
    age_hours => "workbench.publish.page.age_hours", "{count} h old";
    age_days => "workbench.publish.page.age_days", "{count} days old";
    filters => "workbench.publish.page.filters", "Filters";
    all => "workbench.publish.page.all", "All";
    from => "workbench.publish.page.from", "From";
    to => "workbench.publish.page.to", "To";
    contains => "workbench.publish.page.contains", "Contains";
    clear => "workbench.publish.page.clear", "Clear filters";
    apply => "workbench.publish.page.apply", "Show";
    change => "workbench.publish.page.change", "Change values";
    summary => "workbench.publish.page.summary", "Summary";
    takeaway => "workbench.publish.page.takeaway", "Takeaway";
    not_filtered => "workbench.publish.page.not_filtered", "Shows all data, not the filtered rows.";
    rows_match => "workbench.publish.page.rows_match", "{shown} of {total} rows match.";
    no_match => "workbench.publish.page.no_match", "No rows match these filters.";
    not_sorted => "workbench.publish.page.not_sorted", "The rows are in the order of the query, not sorted or grouped as in the notebook.";
    not_pivoted => "workbench.publish.page.not_pivoted", "These are the rows of the query, not the pivot it asks for.";
    needs_script => "workbench.publish.page.needs_script", "The filters need JavaScript. All data is shown.";
    yes => "workbench.publish.page.yes", "Yes";
    no => "workbench.publish.page.no", "No";
    rule_high_low => "workbench.publish.page.rule_high_low", "{measure} is highest for {high} ({high_value}) and lowest for {low} ({low_value}).";
    rule_change_up => "workbench.publish.page.rule_change_up", "{measure} rose from {first_value} on {first} to {last_value} on {last}.";
    rule_change_down => "workbench.publish.page.rule_change_down", "{measure} fell from {first_value} on {first} to {last_value} on {last}.";
    rule_change_flat => "workbench.publish.page.rule_change_flat", "{measure} is {last_value} on {last}, the same as on {first}.";
    rule_single => "workbench.publish.page.rule_single", "{measure} is {value}.";
    rule_rows => "workbench.publish.page.rule_rows", "{count} rows.";
    rule_empty => "workbench.publish.page.rule_empty", "No rows matched.";
    rule_part => "workbench.publish.page.rule_part", "In the first {count} rows: {text}";
}
