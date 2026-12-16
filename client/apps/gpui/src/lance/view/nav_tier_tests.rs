//! Navigation depth: inside a Lance table tab every tool is at most three
//! tiers deep — the group switch, the section tabs, and at most one inner
//! tab row in the section's panel. Panels hosted under an inner tab (the
//! Convert and import tools, Index maintenance, Search Lab lanes) switch
//! with a segmented control or a field, never another tab row.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::lance::model::{LanceSection, LanceSectionGroup, SectionMemory};

/// Inner tab rows each section's panel shows. An exhaustive match, so a new
/// section has to be placed in the map before it compiles.
fn inner_tab_rows(section: LanceSection) -> usize {
    match section {
        LanceSection::Indexes
        | LanceSection::Detective
        | LanceSection::SearchLab
        | LanceSection::IndexLab
        | LanceSection::Observatory
        | LanceSection::Media
        | LanceSection::Management
        | LanceSection::TimeMachine => 1,
        LanceSection::Data
        | LanceSection::Overview
        | LanceSection::Schema
        | LanceSection::Versions
        | LanceSection::Export
        | LanceSection::Search
        | LanceSection::Traces
        | LanceSection::Ingestion
        | LanceSection::Projects => 0,
    }
}

fn all_sections() -> Vec<LanceSection> {
    LanceSectionGroup::ALL
        .into_iter()
        .flat_map(|group| group.sections().iter().copied())
        .collect()
}

#[test]
fn every_section_is_reachable_within_three_tiers() {
    let sections = all_sections();
    assert_eq!(sections.len(), 17, "all 17 tools sit in the strip");
    let unique = sections
        .iter()
        .map(|section| format!("{section:?}"))
        .collect::<BTreeSet<_>>();
    assert_eq!(unique.len(), sections.len(), "no tool is listed twice");
    for section in sections {
        assert!(section.group().sections().contains(&section));
        // Group (1) → section (2) → at most one inner row (3).
        let depth = 2 + inner_tab_rows(section);
        assert!(depth <= 3, "{section:?} is {depth} tiers deep");
    }
}

#[test]
fn remembered_sections_still_restore_per_group() {
    let mut memory = SectionMemory::default();
    for group in LanceSectionGroup::ALL {
        assert_eq!(memory.section_for(group), group.sections()[0]);
    }
    let last = LanceSectionGroup::ALL.map(|group| *group.sections().last().expect("sections"));
    for section in last {
        memory.remember(section);
    }
    // Remembering in one group leaves the others alone.
    memory.remember(LanceSection::Detective);
    assert_eq!(
        memory.section_for(LanceSectionGroup::Retrieve),
        LanceSection::Detective
    );
    assert_eq!(memory.section_for(LanceSectionGroup::Browse), last[0]);
    assert_eq!(memory.section_for(LanceSectionGroup::Inspect), last[2]);
    assert_eq!(memory.section_for(LanceSectionGroup::Change), last[3]);
}

/// The Lance UI's non-test sources, keyed by path under `src/lance`, with
/// comment lines dropped so prose that names a widget doesn't count.
fn lance_sources() -> BTreeMap<String, String> {
    fn walk(dir: &Path, root: &Path, out: &mut BTreeMap<String, String>) {
        let mut entries = std::fs::read_dir(dir)
            .expect("read lance source dir")
            .map(|entry| entry.expect("dir entry").path())
            .collect::<Vec<PathBuf>>();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                walk(&path, root, out);
                continue;
            }
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            if !name.ends_with(".rs") || name.contains("test") {
                continue;
            }
            let code = std::fs::read_to_string(&path)
                .expect("read lance source")
                .replace("\r\n", "\n")
                .lines()
                .filter(|line| !line.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n");
            let relative = path
                .strip_prefix(root)
                .expect("under src/lance")
                .to_string_lossy()
                .replace('\\', "/");
            out.insert(relative, code);
        }
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/lance");
    let mut out = BTreeMap::new();
    walk(&root, &root, &mut out);
    out
}

#[test]
fn tab_rows_are_the_section_strip_and_one_inner_row_per_panel() {
    let sources = lance_sources();
    let tab_bars = sources
        .iter()
        .filter(|(_, code)| code.contains("TabBar::new("))
        .map(|(path, _)| path.as_str())
        .collect::<BTreeSet<_>>();
    assert_eq!(
        tab_bars,
        BTreeSet::from(["tab_fit.rs", "view/render.rs", "view_support.rs"]),
        "only the section strip and the shared inner-row helper build tab bars \
         (both through the fitting strip in tab_fit.rs); a panel under an \
         inner tab switches with a segmented control"
    );
    let inner_rows = sources
        .iter()
        .map(|(path, code)| {
            let calls =
                code.matches("sub_tab_bar(").count() - code.matches("fn sub_tab_bar(").count();
            (path.as_str(), calls)
        })
        .filter(|(_, calls)| *calls > 0)
        .collect::<BTreeMap<_, _>>();
    assert_eq!(
        inner_rows,
        BTreeMap::from([
            ("detective/render.rs", 1),
            ("index_lab/render.rs", 1),
            ("management/render.rs", 1),
            ("media_explorer/render.rs", 1),
            ("observatory/render.rs", 1),
            ("search_lab/render.rs", 1),
            ("time_machine/render.rs", 1),
            // Indexes → Indexes / Maintenance.
            ("view/render.rs", 1),
        ]),
        "one inner tab row per panel, and none inside a panel that is \
         itself hosted under an inner tab (Convert and import, Maintenance)"
    );
    let with_rows = all_sections()
        .into_iter()
        .filter(|section| inner_tab_rows(*section) == 1)
        .count();
    assert_eq!(
        with_rows,
        inner_rows.len(),
        "the tier map and the panels agree on which sections have an inner row"
    );
}
