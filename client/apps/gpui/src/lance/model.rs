use serde_json::Value;

pub const MAX_SEARCH_RESULTS: usize = 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LanceSection {
    Data,
    Overview,
    Schema,
    Indexes,
    Versions,
    /// The export panel (a read), hosted from Management's code.
    Export,
    Search,
    Detective,
    SearchLab,
    IndexLab,
    Observatory,
    Media,
    Management,
    TimeMachine,
    Ingestion,
    Traces,
    Projects,
}

/// The four groups the section strip shows, in strip order. Each section
/// belongs to exactly one group; `⌘1`–`⌘4` (Ctrl elsewhere) jump to them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LanceSectionGroup {
    /// Look at the table itself.
    Browse,
    /// Run and debug retrieval.
    Retrieve,
    /// Inspect embeddings, media and application traces.
    Inspect,
    /// Change the table or work beside it.
    Change,
}

impl LanceSectionGroup {
    pub const ALL: [Self; 4] = [Self::Browse, Self::Retrieve, Self::Inspect, Self::Change];

    /// The group's sections, in strip order.
    pub fn sections(self) -> &'static [LanceSection] {
        match self {
            Self::Browse => &[
                LanceSection::Data,
                LanceSection::Overview,
                LanceSection::Schema,
                LanceSection::Indexes,
                LanceSection::Versions,
                LanceSection::Export,
            ],
            Self::Retrieve => &[
                LanceSection::Search,
                LanceSection::Detective,
                LanceSection::SearchLab,
                LanceSection::IndexLab,
            ],
            Self::Inspect => &[
                LanceSection::Observatory,
                LanceSection::Media,
                LanceSection::Traces,
            ],
            Self::Change => &[
                LanceSection::Management,
                LanceSection::TimeMachine,
                LanceSection::Ingestion,
                LanceSection::Projects,
            ],
        }
    }

    pub fn index(self) -> usize {
        Self::ALL
            .iter()
            .position(|group| *group == self)
            .expect("every group is listed")
    }

    pub fn label_key(self) -> &'static str {
        match self {
            Self::Browse => "lance.table.group_browse",
            Self::Retrieve => "lance.table.group_retrieve",
            Self::Inspect => "lance.table.group_inspect",
            Self::Change => "lance.table.group_change",
        }
    }
}

impl LanceSection {
    pub fn group(self) -> LanceSectionGroup {
        LanceSectionGroup::ALL
            .into_iter()
            .find(|group| group.sections().contains(&self))
            .expect("every section belongs to a group")
    }
}

// ⌘1–⌘4 (Ctrl elsewhere) while a Lance tab has focus: show that group.
gpui::actions!(
    lance,
    [
        GoToLanceBrowse,
        GoToLanceRetrieve,
        GoToLanceInspect,
        GoToLanceChange
    ]
);

// ⌘⌥1–⌘⌥6 (Ctrl+Alt elsewhere) while a Lance tab has focus: show that tab
// of the current section's inner tab row.
gpui::actions!(
    lance,
    [
        GoToLanceTab1,
        GoToLanceTab2,
        GoToLanceTab3,
        GoToLanceTab4,
        GoToLanceTab5,
        GoToLanceTab6
    ]
);

/// The section each group last showed, so switching groups returns to it
/// rather than to the group's first section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SectionMemory([LanceSection; 4]);

impl Default for SectionMemory {
    fn default() -> Self {
        Self(LanceSectionGroup::ALL.map(|group| group.sections()[0]))
    }
}

impl SectionMemory {
    pub fn remember(&mut self, section: LanceSection) {
        self.0[section.group().index()] = section;
    }

    pub fn section_for(&self, group: LanceSectionGroup) -> LanceSection {
        self.0[group.index()]
    }
}

/// How the header states what this tab may change. A historical version or
/// a branch checkout outranks the profile: even a writable profile cannot
/// change them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LanceAccessChip {
    /// The connection allows writes (after review and approval).
    WritesEnabled,
    /// The profile has not opted in to writes, or enforces read-only.
    ReadOnly,
    /// The tab is pinned to a retained, non-latest version.
    Historical(u64),
    /// A read-only tag or branch checkout.
    Checkout(String),
}

impl LanceAccessChip {
    pub fn for_tab(
        profile: &sqlly_core::ConnectionProfile,
        version: Option<u64>,
        checkout: Option<&LanceCheckout>,
    ) -> Self {
        if let Some(checkout) = checkout {
            let (LanceRefLabel::Tag(name) | LanceRefLabel::Branch(name)) = &checkout.label;
            return Self::Checkout(name.clone());
        }
        if let Some(version) = version {
            return Self::Historical(version);
        }
        if profile.selects_only()
            || profile.enforce_read_only
            || crate::mutation_review::direct_write_refusal(profile).is_some()
        {
            Self::ReadOnly
        } else {
            Self::WritesEnabled
        }
    }

    pub fn allows_writes(&self) -> bool {
        matches!(self, Self::WritesEnabled)
    }
}

/// DataFusion identifier quoting: double quotes, embedded quotes doubled.
pub fn quote_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

/// The named reference a Lance tab reads from, shown in its breadcrumb.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum LanceRefLabel {
    Tag(String),
    Branch(String),
}

/// A read-only checkout by tag or branch. A tag on the main branch is read
/// as its version; anything on another branch goes through a checkout of
/// that branch, because version numbers are per branch.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LanceCheckout {
    pub label: LanceRefLabel,
    /// `None` is the main branch.
    pub branch: Option<String>,
    /// The tag's version; `None` for a branch head.
    pub version: Option<u64>,
}

impl LanceCheckout {
    pub fn tag(name: impl Into<String>, branch: Option<String>, version: u64) -> Self {
        Self {
            label: LanceRefLabel::Tag(name.into()),
            branch,
            version: Some(version),
        }
    }

    pub fn branch(name: impl Into<String>) -> Self {
        let name = name.into();
        Self {
            label: LanceRefLabel::Branch(name.clone()),
            branch: Some(name),
            version: None,
        }
    }

    /// Whether reads need a branch checkout rather than a main-branch version.
    pub fn is_branch_checkout(&self) -> bool {
        self.branch.is_some()
    }

    /// The main-branch version the tab pins, when there is one.
    pub fn main_version(&self) -> Option<u64> {
        if self.is_branch_checkout() {
            None
        } else {
            self.version
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VectorInputError {
    MalformedJson,
    NotAnArray,
    Empty,
    NonNumericComponent { index: usize },
    NonFiniteComponent { index: usize },
    DimensionMismatch { expected: usize, actual: usize },
}

pub fn parse_query_vector(
    input: &str,
    expected_dimensions: Option<usize>,
) -> Result<Vec<f32>, VectorInputError> {
    let value: Value = serde_json::from_str(input).map_err(|_| VectorInputError::MalformedJson)?;
    let components = value.as_array().ok_or(VectorInputError::NotAnArray)?;
    if components.is_empty() {
        return Err(VectorInputError::Empty);
    }
    if let Some(expected) = expected_dimensions
        && expected != components.len()
    {
        return Err(VectorInputError::DimensionMismatch {
            expected,
            actual: components.len(),
        });
    }

    components
        .iter()
        .enumerate()
        .map(|(index, component)| {
            let value = component
                .as_f64()
                .ok_or(VectorInputError::NonNumericComponent { index })?;
            let converted = value as f32;
            if !value.is_finite() || !converted.is_finite() {
                return Err(VectorInputError::NonFiniteComponent { index });
            }
            Ok(converted)
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TopKError;

pub fn parse_top_k(input: &str) -> Result<usize, TopKError> {
    let value = input.trim().parse::<usize>().map_err(|_| TopKError)?;
    if (1..=MAX_SEARCH_RESULTS).contains(&value) {
        Ok(value)
    } else {
        Err(TopKError)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_finite_vector() {
        assert_eq!(
            parse_query_vector("[0.1, -2, 3e2]", Some(3)).unwrap(),
            vec![0.1, -2.0, 300.0]
        );
    }

    #[test]
    fn rejects_malformed_non_array_and_empty_input() {
        assert_eq!(
            parse_query_vector("[0.1", None),
            Err(VectorInputError::MalformedJson)
        );
        assert_eq!(
            parse_query_vector("{\"vector\":[1]}", None),
            Err(VectorInputError::NotAnArray)
        );
        assert_eq!(parse_query_vector("[]", None), Err(VectorInputError::Empty));
    }

    #[test]
    fn rejects_non_numeric_and_non_finite_components() {
        assert_eq!(
            parse_query_vector("[1, null]", None),
            Err(VectorInputError::NonNumericComponent { index: 1 })
        );
        assert_eq!(
            parse_query_vector("[1e100]", None),
            Err(VectorInputError::NonFiniteComponent { index: 0 })
        );
        assert_eq!(
            parse_query_vector("NaN", None),
            Err(VectorInputError::MalformedJson)
        );
    }

    #[test]
    fn checks_dimensions_before_running() {
        assert_eq!(
            parse_query_vector("[1, 2]", Some(3)),
            Err(VectorInputError::DimensionMismatch {
                expected: 3,
                actual: 2
            })
        );
    }

    #[test]
    fn checkouts_read_main_tags_by_version_and_branches_by_checkout() {
        let main_tag = LanceCheckout::tag("release", None, 4);
        assert!(!main_tag.is_branch_checkout());
        assert_eq!(main_tag.main_version(), Some(4));
        let branch_tag = LanceCheckout::tag("trial", Some("exp".into()), 2);
        assert!(branch_tag.is_branch_checkout());
        assert_eq!(branch_tag.main_version(), None);
        let branch = LanceCheckout::branch("exp");
        assert_eq!(branch.label, LanceRefLabel::Branch("exp".into()));
        assert_eq!(branch.main_version(), None);
        assert_ne!(main_tag, branch_tag);
    }

    #[test]
    fn every_section_is_in_exactly_one_group_and_memory_returns_to_it() {
        let grouped: Vec<_> = LanceSectionGroup::ALL
            .iter()
            .flat_map(|group| group.sections().iter().copied())
            .collect();
        assert_eq!(grouped.len(), 17);
        // Export is a read: it lives in Browse, not Change.
        assert_eq!(LanceSection::Export.group(), LanceSectionGroup::Browse);
        for section in &grouped {
            assert_eq!(grouped.iter().filter(|s| *s == section).count(), 1);
            assert!(section.group().sections().contains(section));
        }
        assert_eq!(LanceSection::Traces.group(), LanceSectionGroup::Inspect);
        assert_eq!(LanceSection::TimeMachine.group(), LanceSectionGroup::Change);

        let mut memory = SectionMemory::default();
        assert_eq!(
            memory.section_for(LanceSectionGroup::Retrieve),
            LanceSection::Search
        );
        memory.remember(LanceSection::IndexLab);
        memory.remember(LanceSection::Versions);
        assert_eq!(
            memory.section_for(LanceSectionGroup::Retrieve),
            LanceSection::IndexLab
        );
        assert_eq!(
            memory.section_for(LanceSectionGroup::Browse),
            LanceSection::Versions
        );
        assert_eq!(
            memory.section_for(LanceSectionGroup::Change),
            LanceSection::Management
        );
    }

    #[test]
    fn access_chip_ranks_checkout_then_version_then_profile() {
        let mut profile = sqlly_core::ConnectionProfile::lance_local(
            "raw",
            "/tmp/table.lance",
            sqlly_lang::sqlmodel::DatabaseType::Lance,
        )
        .unwrap();
        assert_eq!(
            LanceAccessChip::for_tab(&profile, None, None),
            LanceAccessChip::ReadOnly
        );
        profile.block_all_but_select = false;
        profile.enforce_read_only = false;
        let chip = LanceAccessChip::for_tab(&profile, None, None);
        assert_eq!(chip, LanceAccessChip::WritesEnabled);
        assert!(chip.allows_writes());
        assert_eq!(
            LanceAccessChip::for_tab(&profile, Some(7), None),
            LanceAccessChip::Historical(7)
        );
        let branch = LanceCheckout::branch("exp");
        assert_eq!(
            LanceAccessChip::for_tab(&profile, Some(7), Some(&branch)),
            LanceAccessChip::Checkout("exp".into())
        );
        profile.enforce_read_only = true;
        assert!(!LanceAccessChip::for_tab(&profile, None, None).allows_writes());
    }

    #[test]
    fn top_k_is_bounded() {
        assert_eq!(parse_top_k(" 10 "), Ok(10));
        assert_eq!(parse_top_k("0"), Err(TopKError));
        assert_eq!(parse_top_k("1001"), Err(TopKError));
        assert_eq!(parse_top_k("1.5"), Err(TopKError));
        assert_eq!(parse_top_k(""), Err(TopKError));
    }
}
