//! The tabs inside a Lance section (Search Lab › Results, Embedding
//! Observatory › Scatter…): one palette command each, so every tool and
//! inner tab is a typed jump instead of a remembered click path, plus the
//! numbered ⌘⌥1–⌘⌥6 (Ctrl+Alt elsewhere) jumps within the current section.

use super::model::LanceSection;

/// One tab inside a section, in the order its tab row shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InnerTab {
    /// The palette command that jumps here.
    pub command_id: &'static str,
    pub section: LanceSection,
    /// Position in the section's tab row.
    pub index: usize,
    /// The tab row's own label key.
    pub label_key: &'static str,
    /// The palette command's title key ("Lance: Search Lab › Results").
    pub title_key: &'static str,
}

const fn tab(
    command_id: &'static str,
    section: LanceSection,
    index: usize,
    label_key: &'static str,
    title_key: &'static str,
) -> InnerTab {
    InnerTab {
        command_id,
        section,
        index,
        label_key,
        title_key,
    }
}

/// Every inner tab of every section, grouped by section in strip order.
pub const INNER_TABS: &[InnerTab] = &[
    tab(
        "lance.tab.indexes.list",
        LanceSection::Indexes,
        0,
        "lance.table.indexes_list_subtab",
        "command_palette.lance_tab_indexes_list",
    ),
    tab(
        "lance.tab.indexes.maintenance",
        LanceSection::Indexes,
        1,
        "lance.table.maintenance_subtab",
        "command_palette.lance_tab_indexes_maintenance",
    ),
    tab(
        "lance.tab.detective.query",
        LanceSection::Detective,
        0,
        "lance.detective.query_tab",
        "command_palette.lance_tab_detective_query",
    ),
    tab(
        "lance.tab.detective.diagnosis",
        LanceSection::Detective,
        1,
        "lance.detective.diagnosis_tab",
        "command_palette.lance_tab_detective_diagnosis",
    ),
    tab(
        "lance.tab.detective.counterfactual",
        LanceSection::Detective,
        2,
        "lance.detective.counterfactual_tab",
        "command_palette.lance_tab_detective_counterfactual",
    ),
    tab(
        "lance.tab.searchLab.setup",
        LanceSection::SearchLab,
        0,
        "lance.search_lab.setup_tab",
        "command_palette.lance_tab_search_lab_setup",
    ),
    tab(
        "lance.tab.searchLab.results",
        LanceSection::SearchLab,
        1,
        "lance.search_lab.results_tab",
        "command_palette.lance_tab_search_lab_results",
    ),
    tab(
        "lance.tab.searchLab.tradeoffs",
        LanceSection::SearchLab,
        2,
        "lance.search_lab.tradeoffs_tab",
        "command_palette.lance_tab_search_lab_tradeoffs",
    ),
    tab(
        "lance.tab.searchLab.judgments",
        LanceSection::SearchLab,
        3,
        "lance.search_lab.judgments_tab",
        "command_palette.lance_tab_search_lab_judgments",
    ),
    tab(
        "lance.tab.indexLab.setup",
        LanceSection::IndexLab,
        0,
        "lance.index_lab.setup_tab",
        "command_palette.lance_tab_index_lab_setup",
    ),
    tab(
        "lance.tab.indexLab.results",
        LanceSection::IndexLab,
        1,
        "lance.index_lab.results_tab",
        "command_palette.lance_tab_index_lab_results",
    ),
    tab(
        "lance.tab.indexLab.evidence",
        LanceSection::IndexLab,
        2,
        "lance.index_lab.evidence_tab",
        "command_palette.lance_tab_index_lab_evidence",
    ),
    tab(
        "lance.tab.indexLab.storage",
        LanceSection::IndexLab,
        3,
        "lance.index_lab.storage_tab",
        "command_palette.lance_tab_index_lab_storage",
    ),
    tab(
        "lance.tab.indexLab.rehearsal",
        LanceSection::IndexLab,
        4,
        "lance.index_lab.rehearsal_tab",
        "command_palette.lance_tab_index_lab_rehearsal",
    ),
    tab(
        "lance.tab.observatory.profile",
        LanceSection::Observatory,
        0,
        "lance.observatory.profile_tab",
        "command_palette.lance_tab_observatory_profile",
    ),
    tab(
        "lance.tab.observatory.scatter",
        LanceSection::Observatory,
        1,
        "lance.observatory.scatter_tab",
        "command_palette.lance_tab_observatory_scatter",
    ),
    tab(
        "lance.tab.observatory.sample",
        LanceSection::Observatory,
        2,
        "lance.observatory.sample_tab",
        "command_palette.lance_tab_observatory_sample",
    ),
    tab(
        "lance.tab.observatory.versions",
        LanceSection::Observatory,
        3,
        "lance.observatory.versions_tab",
        "command_palette.lance_tab_observatory_versions",
    ),
    tab(
        "lance.tab.observatory.rules",
        LanceSection::Observatory,
        4,
        "lance.observatory.rules_tab",
        "command_palette.lance_tab_observatory_rules",
    ),
    tab(
        "lance.tab.observatory.repair",
        LanceSection::Observatory,
        5,
        "lance.observatory.repair_tab",
        "command_palette.lance_tab_observatory_repair",
    ),
    tab(
        "lance.tab.media.gallery",
        LanceSection::Media,
        0,
        "lance.media.gallery_tab",
        "command_palette.lance_tab_media_gallery",
    ),
    tab(
        "lance.tab.media.neighbors",
        LanceSection::Media,
        1,
        "lance.media.neighbors_tab",
        "command_palette.lance_tab_media_neighbors",
    ),
    tab(
        "lance.tab.media.search",
        LanceSection::Media,
        2,
        "lance.media.search_tab",
        "command_palette.lance_tab_media_search",
    ),
    tab(
        "lance.tab.media.timing",
        LanceSection::Media,
        3,
        "lance.media.timing_tab",
        "command_palette.lance_tab_media_timing",
    ),
    tab(
        "lance.tab.media.review",
        LanceSection::Media,
        4,
        "lance.media.review_tab",
        "command_palette.lance_tab_media_review",
    ),
    tab(
        "lance.tab.management.changeRows",
        LanceSection::Management,
        0,
        "lance.management.mutation_tab",
        "command_palette.lance_tab_management_change_rows",
    ),
    tab(
        "lance.tab.management.import",
        LanceSection::Management,
        1,
        "lance.management.import_tab",
        "command_palette.lance_tab_management_import",
    ),
    tab(
        "lance.tab.management.convert",
        LanceSection::Management,
        2,
        "lance.management.interop_tab",
        "command_palette.lance_tab_management_convert",
    ),
    tab(
        "lance.tab.management.tables",
        LanceSection::Management,
        3,
        "lance.management.catalog_tab",
        "command_palette.lance_tab_management_tables",
    ),
    tab(
        "lance.tab.timeMachine.diff",
        LanceSection::TimeMachine,
        0,
        "lance.time_machine.diff_tab",
        "command_palette.lance_tab_time_machine_diff",
    ),
    tab(
        "lance.tab.timeMachine.restore",
        LanceSection::TimeMachine,
        1,
        "lance.time_machine.restore_tab",
        "command_palette.lance_tab_time_machine_restore",
    ),
    tab(
        "lance.tab.timeMachine.impact",
        LanceSection::TimeMachine,
        2,
        "lance.time_machine.impact_tab",
        "command_palette.lance_tab_time_machine_impact",
    ),
    tab(
        "lance.tab.timeMachine.references",
        LanceSection::TimeMachine,
        3,
        "lance.time_machine.refs_tab",
        "command_palette.lance_tab_time_machine_references",
    ),
];

/// The most tabs any section holds; the numbered jumps go this far.
pub const MAX_INNER_TABS: usize = 6;

/// The numbered jump commands, `lance.goToTab1`…, in key order.
pub const NUMBERED_TAB_COMMANDS: [&str; MAX_INNER_TABS] = [
    "lance.goToTab1",
    "lance.goToTab2",
    "lance.goToTab3",
    "lance.goToTab4",
    "lance.goToTab5",
    "lance.goToTab6",
];

/// The inner tab a palette command jumps to.
pub fn inner_tab_for_command(command_id: &str) -> Option<InnerTab> {
    INNER_TABS
        .iter()
        .find(|tab| tab.command_id == command_id)
        .copied()
}

/// How many tabs `section`'s tab row shows (0 for a section without one).
pub fn inner_tab_count(section: LanceSection) -> usize {
    INNER_TABS
        .iter()
        .filter(|tab| tab.section == section)
        .count()
}

/// The zero-based tab a numbered jump command selects.
pub fn numbered_tab_index(command_id: &str) -> Option<usize> {
    NUMBERED_TAB_COMMANDS
        .iter()
        .position(|command| *command == command_id)
}

/// The section title the palette names a tool by.
pub fn section_title_key(section: LanceSection) -> &'static str {
    match section {
        LanceSection::Indexes => "lance.table.indexes_tab",
        LanceSection::Detective => "lance.detective.title",
        LanceSection::SearchLab => "lance.search_lab.title",
        LanceSection::IndexLab => "lance.index_lab.title",
        LanceSection::Observatory => "lance.observatory.title",
        LanceSection::Media => "lance.media.title",
        LanceSection::Management => "lance.management.title",
        LanceSection::Data => "lance.table.data_tab",
        LanceSection::Overview => "lance.table.overview_tab",
        LanceSection::Schema => "lance.table.schema_tab",
        LanceSection::Versions => "lance.table.versions_tab",
        LanceSection::Export => "lance.table.export_section",
        LanceSection::Search => "lance.table.search_tab",
        LanceSection::TimeMachine => "lance.time_machine.title",
        LanceSection::Ingestion => "lance.table.ingestion_section",
        LanceSection::Traces => "lance.table.traces_section",
        LanceSection::Projects => "lance.table.projects_section",
    }
}

/// "Lance: Search Lab › Results", in the UI language.
pub fn palette_title(tab: &InnerTab) -> String {
    crate::localization::text(tab.title_key)
}

/// "Lance: Tab 3 of This Section", in the UI language.
pub fn numbered_palette_title(index: usize) -> String {
    crate::localization::format(
        "command_palette.lance_numbered_tab_jump",
        &[("number", (index + 1).to_string())],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_inner_tab_command_is_unique_and_in_tab_order() {
        let mut ids: Vec<&str> = INNER_TABS.iter().map(|tab| tab.command_id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), INNER_TABS.len());
        for section in INNER_TABS.iter().map(|tab| tab.section) {
            let indexes: Vec<usize> = INNER_TABS
                .iter()
                .filter(|tab| tab.section == section)
                .map(|tab| tab.index)
                .collect();
            assert_eq!(
                indexes,
                (0..indexes.len()).collect::<Vec<_>>(),
                "{section:?}"
            );
            assert!(indexes.len() <= MAX_INNER_TABS);
        }
    }

    #[test]
    fn palette_commands_map_to_their_section_and_tab() {
        let results = inner_tab_for_command("lance.tab.searchLab.results").unwrap();
        assert_eq!(results.section, LanceSection::SearchLab);
        assert_eq!(results.index, 1);
        let scatter = inner_tab_for_command("lance.tab.observatory.scatter").unwrap();
        assert_eq!(scatter.section, LanceSection::Observatory);
        assert_eq!(scatter.index, 1);
        let maintenance = inner_tab_for_command("lance.tab.indexes.maintenance").unwrap();
        assert_eq!(maintenance.section, LanceSection::Indexes);
        assert_eq!(maintenance.index, 1);
        let convert = inner_tab_for_command("lance.tab.management.convert").unwrap();
        assert_eq!(
            (convert.section, convert.index),
            (LanceSection::Management, 2)
        );
        assert!(inner_tab_for_command("lance.goToData").is_none());
        assert_eq!(inner_tab_count(LanceSection::Observatory), 6);
        assert_eq!(inner_tab_count(LanceSection::Search), 0);
        let restore = inner_tab_for_command("lance.tab.timeMachine.restore").unwrap();
        assert_eq!(
            (restore.section, restore.index),
            (LanceSection::TimeMachine, 1)
        );
        assert_eq!(numbered_tab_index("lance.goToTab1"), Some(0));
        assert_eq!(numbered_tab_index("lance.goToTab6"), Some(5));
        assert_eq!(numbered_tab_index("lance.goToTab7"), None);
    }

    #[test]
    fn table_matches_each_views_tab_row() {
        use crate::lance::detective::RetrievalDetectiveView;
        use crate::lance::index_lab::IndexLabView;
        use crate::lance::management::LanceManagementView;
        use crate::lance::media_explorer::MediaExplorerView;
        use crate::lance::observatory::ObservatoryView;
        use crate::lance::search_lab::SearchLabView;
        use crate::lance::time_machine::LanceTimeMachineView;
        assert_eq!(inner_tab_count(LanceSection::Indexes), 2);
        assert_eq!(
            inner_tab_count(LanceSection::Detective),
            RetrievalDetectiveView::tab_count()
        );
        assert_eq!(
            inner_tab_count(LanceSection::SearchLab),
            SearchLabView::tab_count()
        );
        assert_eq!(
            inner_tab_count(LanceSection::IndexLab),
            IndexLabView::tab_count()
        );
        assert_eq!(
            inner_tab_count(LanceSection::Observatory),
            ObservatoryView::tab_count()
        );
        assert_eq!(
            inner_tab_count(LanceSection::Media),
            MediaExplorerView::tab_count()
        );
        assert_eq!(
            inner_tab_count(LanceSection::Management),
            LanceManagementView::tab_count()
        );
        assert_eq!(
            inner_tab_count(LanceSection::TimeMachine),
            LanceTimeMachineView::tab_count()
        );
    }

    #[test]
    fn titles_name_the_tool_and_the_tab() {
        for tab in INNER_TABS {
            assert!(sqlly_i18n::contains_key(tab.label_key), "{}", tab.label_key);
            assert!(sqlly_i18n::contains_key(section_title_key(tab.section)));
            assert!(sqlly_i18n::contains_key(tab.title_key), "{}", tab.title_key);
        }
        let results = inner_tab_for_command("lance.tab.searchLab.results").unwrap();
        let title = palette_title(&results);
        assert!(title.starts_with("Lance: "), "{title}");
        assert!(title.contains(" › "), "{title}");
        assert!(title.ends_with(&crate::localization::text("lance.search_lab.results_tab")));
    }
}
