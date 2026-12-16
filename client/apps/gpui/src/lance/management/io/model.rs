//! Pure form and state logic for the Convert and import tab: dataset
//! conversion, media folder import, chunked imports with recovery, and
//! transfer code export. Nothing here touches the file system or the UI.

use std::path::{Path, PathBuf};

use sqlly_lance::transfer::{
    DatasetFormat, MediaStorage, PartialImport, RecipeFormat, RecoveryAction, TransferCodeLanguage,
    TransferFormat, TransferPhase, TransferRecipe,
};

use crate::lance::management_model::WritePermission;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IoSection {
    Convert,
    Media,
    LargeImport,
    Code,
}

impl IoSection {
    pub(crate) const ALL: [Self; 4] = [Self::Convert, Self::Media, Self::LargeImport, Self::Code];

    /// The tool's name on the panel's segmented switch.
    pub(crate) fn label_key(self) -> &'static str {
        match self {
            Self::Convert => "lance.io.convert_tab",
            Self::Media => "lance.io.media_tab",
            Self::LargeImport => "lance.io.large_import_tab",
            Self::Code => "lance.io.code_tab",
        }
    }
}

/// Why a write from this tab is refused before it reaches the backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriteBlock {
    ProfileReadOnly,
    RuntimeReadOnly,
    Historical(u64),
}

impl WriteBlock {
    pub(crate) fn from_permission(permission: WritePermission) -> Option<Self> {
        if let Some(version) = permission.historical_checkout {
            return Some(Self::Historical(version));
        }
        if !permission.profile_write_opt_in {
            return Some(Self::ProfileReadOnly);
        }
        permission
            .runtime_read_only
            .then_some(Self::RuntimeReadOnly)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum IoValidation {
    SourceRequired,
    TargetRequired,
    FolderRequired,
    TableRequired,
    TableInvalid,
    LanceToLance,
    StorageChoiceRequired,
    ScanRequired,
    ManifestEmpty,
    Write(WriteBlock),
}

/// The approved file formats a conversion reads and writes.
pub(crate) const DATASET_FORMATS: [DatasetFormat; 3] = [
    DatasetFormat::Lance,
    DatasetFormat::Parquet,
    DatasetFormat::ArrowIpc,
];

pub(crate) const RECIPE_FORMATS: [RecipeFormat; 5] = [
    RecipeFormat::Lance,
    RecipeFormat::Parquet,
    RecipeFormat::ArrowIpc,
    RecipeFormat::Csv,
    RecipeFormat::JsonLines,
];

pub(crate) const IMPORT_FORMATS: [TransferFormat; 4] = [
    TransferFormat::Csv,
    TransferFormat::JsonLines,
    TransferFormat::Parquet,
    TransferFormat::ArrowIpc,
];

pub(crate) const CODE_LANGUAGES: [TransferCodeLanguage; 2] =
    [TransferCodeLanguage::Python, TransferCodeLanguage::Rust];

pub(crate) fn dataset_format_name(format: DatasetFormat) -> &'static str {
    match format {
        DatasetFormat::Lance => "Lance",
        DatasetFormat::Parquet => "Parquet",
        DatasetFormat::ArrowIpc => "Arrow IPC",
    }
}

pub(crate) fn recipe_format_name(format: RecipeFormat) -> &'static str {
    match format {
        RecipeFormat::Lance => "Lance",
        RecipeFormat::Parquet => "Parquet",
        RecipeFormat::ArrowIpc => "Arrow IPC",
        RecipeFormat::Csv => "CSV",
        RecipeFormat::JsonLines => "JSON Lines",
    }
}

pub(crate) fn import_format_name(format: TransferFormat) -> &'static str {
    match format {
        TransferFormat::Csv => "CSV",
        TransferFormat::JsonLines => "JSON Lines",
        TransferFormat::Parquet => "Parquet",
        TransferFormat::ArrowIpc => "Arrow IPC",
    }
}

pub(crate) fn language_name(language: TransferCodeLanguage) -> &'static str {
    match language {
        TransferCodeLanguage::Python => "Python",
        TransferCodeLanguage::Rust => "Rust",
    }
}

/// The import format a file name implies, used to resume a run whose
/// checkpoint only records the source path.
pub(crate) fn format_for_path(path: &Path) -> Option<TransferFormat> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    match extension.as_str() {
        "csv" => Some(TransferFormat::Csv),
        "json" | "jsonl" | "ndjson" => Some(TransferFormat::JsonLines),
        "parquet" => Some(TransferFormat::Parquet),
        "arrow" | "arrows" | "ipc" | "feather" => Some(TransferFormat::ArrowIpc),
        _ => None,
    }
}

/// The catalog key that names a progress phase.
pub(crate) fn phase_key(phase: TransferPhase) -> &'static str {
    match phase {
        TransferPhase::Inspect => "lance.io.phase_inspect",
        TransferPhase::Import => "lance.io.phase_import",
        TransferPhase::Export => "lance.io.phase_export",
        TransferPhase::Convert => "lance.io.phase_convert",
        TransferPhase::Validate => "lance.io.phase_validate",
    }
}

fn table_name_is_valid(table: &str) -> bool {
    !(table.is_empty() || table == "." || table == ".." || table.contains(['/', '\\', '\0']))
}

fn validated_table(table: &str) -> Result<String, IoValidation> {
    let table = table.trim();
    if table.is_empty() {
        return Err(IoValidation::TableRequired);
    }
    if !table_name_is_valid(table) {
        return Err(IoValidation::TableInvalid);
    }
    Ok(table.to_owned())
}

fn require_writable(permission: WritePermission) -> Result<(), IoValidation> {
    match WriteBlock::from_permission(permission) {
        Some(block) => Err(IoValidation::Write(block)),
        None => Ok(()),
    }
}

/// A lexical "is `path` inside `root`" check; the backend repeats it on
/// canonical paths before writing.
pub(crate) fn is_within(path: &Path, root: &Path) -> bool {
    path.starts_with(root)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConvertRequest {
    pub source: PathBuf,
    pub source_format: DatasetFormat,
    pub target: PathBuf,
    pub target_format: DatasetFormat,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConvertForm {
    pub source: String,
    pub source_format: DatasetFormat,
    pub target: String,
    pub target_format: DatasetFormat,
}

impl Default for ConvertForm {
    fn default() -> Self {
        Self {
            source: String::new(),
            source_format: DatasetFormat::Lance,
            target: String::new(),
            target_format: DatasetFormat::Parquet,
        }
    }
}

impl ConvertForm {
    /// Builds the request. A conversion writes a new file or dataset, so a
    /// target inside the connection's own directory follows the connection's
    /// read-only rules; anywhere else it is the user's own destination.
    pub(crate) fn request(
        &self,
        connection_root: Option<&Path>,
        permission: WritePermission,
    ) -> Result<ConvertRequest, IoValidation> {
        let source = self.source.trim();
        if source.is_empty() {
            return Err(IoValidation::SourceRequired);
        }
        let target = self.target.trim();
        if target.is_empty() {
            return Err(IoValidation::TargetRequired);
        }
        if self.source_format == DatasetFormat::Lance && self.target_format == DatasetFormat::Lance
        {
            return Err(IoValidation::LanceToLance);
        }
        let target = PathBuf::from(target);
        if connection_root.is_some_and(|root| is_within(&target, root)) {
            require_writable(permission)?;
        }
        Ok(ConvertRequest {
            source: PathBuf::from(source),
            source_format: self.source_format,
            target,
            target_format: self.target_format,
        })
    }

    /// The extension a new target should carry for the chosen format.
    pub(crate) fn target_extension(&self) -> &'static str {
        match self.target_format {
            DatasetFormat::Lance => "lance",
            DatasetFormat::Parquet => "parquet",
            DatasetFormat::ArrowIpc => "arrow",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MediaScanRequest {
    pub folder: PathBuf,
    pub include_unrecognized: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MediaImportPlan {
    pub storage: MediaStorage,
    pub table: String,
}

/// The media folder form. Storage has no default: the user must choose
/// between embedding the bytes and keeping file links before scanning.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct MediaForm {
    pub folder: String,
    pub storage: Option<MediaStorage>,
    pub include_unrecognized: bool,
    pub table: String,
}

impl MediaForm {
    pub(crate) fn scan_request(&self) -> Result<MediaScanRequest, IoValidation> {
        let folder = self.folder.trim();
        if folder.is_empty() {
            return Err(IoValidation::FolderRequired);
        }
        if self.storage.is_none() {
            return Err(IoValidation::StorageChoiceRequired);
        }
        Ok(MediaScanRequest {
            folder: PathBuf::from(folder),
            include_unrecognized: self.include_unrecognized,
        })
    }

    /// `manifest_entries` is `None` until a scan finished.
    pub(crate) fn import_plan(
        &self,
        manifest_entries: Option<usize>,
        permission: WritePermission,
    ) -> Result<MediaImportPlan, IoValidation> {
        require_writable(permission)?;
        let storage = self.storage.ok_or(IoValidation::StorageChoiceRequired)?;
        match manifest_entries {
            None => return Err(IoValidation::ScanRequired),
            Some(0) => return Err(IoValidation::ManifestEmpty),
            Some(_) => {}
        }
        Ok(MediaImportPlan {
            storage,
            table: validated_table(&self.table)?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChunkedImportRequest {
    pub source: PathBuf,
    pub format: TransferFormat,
    pub table: String,
}

impl ChunkedImportRequest {
    /// The folder a chunked import stages in and publishes to: the folder
    /// that holds the source file.
    pub(crate) fn root(&self) -> PathBuf {
        self.source
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
    }

    pub(crate) fn destination(&self) -> PathBuf {
        self.root().join(format!("{}.lance", self.table))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChunkedForm {
    pub source: String,
    pub format: TransferFormat,
    pub table: String,
}

impl Default for ChunkedForm {
    fn default() -> Self {
        Self {
            source: String::new(),
            format: TransferFormat::Csv,
            table: String::new(),
        }
    }
}

impl ChunkedForm {
    pub(crate) fn request(
        &self,
        permission: WritePermission,
    ) -> Result<ChunkedImportRequest, IoValidation> {
        require_writable(permission)?;
        let source = self.source.trim();
        if source.is_empty() {
            return Err(IoValidation::SourceRequired);
        }
        Ok(ChunkedImportRequest {
            source: PathBuf::from(source),
            format: self.format,
            table: validated_table(&self.table)?,
        })
    }

    /// The folder whose partial imports the recovery list shows.
    pub(crate) fn recovery_root(&self) -> Option<PathBuf> {
        let source = self.source.trim();
        if source.is_empty() {
            return None;
        }
        let parent = Path::new(source).parent()?;
        (!parent.as_os_str().is_empty()).then(|| parent.to_path_buf())
    }
}

/// What the recovery list offers for one partial import: exactly the actions
/// the backend lists as safe, in a stable order, each with whether it can run
/// right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OfferedAction {
    pub action: RecoveryAction,
    pub enabled: bool,
}

pub(crate) fn offered_actions(
    partial: &PartialImport,
    permission: WritePermission,
) -> Vec<OfferedAction> {
    let writable = WriteBlock::from_permission(permission).is_none();
    [
        RecoveryAction::Resume,
        RecoveryAction::Publish,
        RecoveryAction::Discard,
    ]
    .into_iter()
    .filter(|action| partial.actions.contains(action))
    .map(|action| OfferedAction {
        action,
        enabled: writable
            && (action != RecoveryAction::Resume || resume_request(partial).is_some()),
    })
    .collect()
}

/// The request a resume repeats: the recorded source, its format and table.
pub(crate) fn resume_request(partial: &PartialImport) -> Option<ChunkedImportRequest> {
    let source = partial.source_path.clone()?;
    let format = format_for_path(&source)?;
    let table = partial.table.clone()?;
    Some(ChunkedImportRequest {
        source,
        format,
        table,
    })
}

/// Discarding deletes staged data, so it takes a second, explicit click on
/// the same run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DiscardConfirmation {
    pending: Option<String>,
}

impl DiscardConfirmation {
    pub(crate) fn request(&mut self, run_id: &str) {
        self.pending = Some(run_id.to_owned());
    }

    pub(crate) fn is_pending(&self, run_id: &str) -> bool {
        self.pending.as_deref() == Some(run_id)
    }

    /// `true` (and cleared) only when `run_id` is the run awaiting
    /// confirmation.
    pub(crate) fn confirm(&mut self, run_id: &str) -> bool {
        if self.is_pending(run_id) {
            self.pending = None;
            true
        } else {
            false
        }
    }

    pub(crate) fn clear(&mut self) {
        self.pending = None;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CodeForm {
    pub source_format: DatasetFormat,
    pub target_format: RecipeFormat,
    pub language: TransferCodeLanguage,
}

impl Default for CodeForm {
    fn default() -> Self {
        Self {
            source_format: DatasetFormat::Lance,
            target_format: RecipeFormat::Parquet,
            language: TransferCodeLanguage::Python,
        }
    }
}

impl CodeForm {
    pub(crate) fn recipe(&self) -> Result<TransferRecipe, IoValidation> {
        if self.source_format == DatasetFormat::Lance && self.target_format == RecipeFormat::Lance {
            return Err(IoValidation::LanceToLance);
        }
        Ok(TransferRecipe::new(self.source_format, self.target_format))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn writable() -> WritePermission {
        WritePermission {
            profile_write_opt_in: true,
            runtime_read_only: false,
            historical_checkout: None,
        }
    }

    fn read_only() -> WritePermission {
        WritePermission {
            profile_write_opt_in: false,
            ..writable()
        }
    }

    fn historical() -> WritePermission {
        WritePermission {
            historical_checkout: Some(4),
            ..writable()
        }
    }

    fn partial(actions: Vec<RecoveryAction>) -> PartialImport {
        PartialImport {
            run_id: "run-1".into(),
            table: Some("items".into()),
            source_path: Some(PathBuf::from("/data/items.csv")),
            state: None,
            staging_version: Some(2),
            committed_source_rows: 10,
            accepted_rows: 10,
            source_changed: false,
            failure: None,
            updated_at: None,
            actions,
        }
    }

    #[test]
    fn write_blocks_rank_history_over_profile_mode() {
        assert_eq!(WriteBlock::from_permission(writable()), None);
        assert_eq!(
            WriteBlock::from_permission(read_only()),
            Some(WriteBlock::ProfileReadOnly)
        );
        let runtime = WritePermission {
            runtime_read_only: true,
            ..writable()
        };
        assert_eq!(
            WriteBlock::from_permission(runtime),
            Some(WriteBlock::RuntimeReadOnly)
        );
        let both = WritePermission {
            historical_checkout: Some(3),
            ..read_only()
        };
        assert_eq!(
            WriteBlock::from_permission(both),
            Some(WriteBlock::Historical(3))
        );
    }

    #[test]
    fn convert_form_requires_paths_and_rejects_lance_to_lance() {
        let mut form = ConvertForm::default();
        assert_eq!(
            form.request(None, writable()),
            Err(IoValidation::SourceRequired)
        );
        form.source = "/in/items.lance".into();
        assert_eq!(
            form.request(None, writable()),
            Err(IoValidation::TargetRequired)
        );
        form.target = "/out/items.parquet".into();
        let request = form.request(None, writable()).unwrap();
        assert_eq!(request.target, PathBuf::from("/out/items.parquet"));
        assert_eq!(request.source_format, DatasetFormat::Lance);
        form.target_format = DatasetFormat::Lance;
        assert_eq!(
            form.request(None, writable()),
            Err(IoValidation::LanceToLance)
        );
    }

    #[test]
    fn converting_into_the_connection_directory_follows_read_only_rules() {
        let form = ConvertForm {
            source: "/elsewhere/items.parquet".into(),
            source_format: DatasetFormat::Parquet,
            target: "/db/items_copy.lance".into(),
            target_format: DatasetFormat::Lance,
        };
        let root = Path::new("/db");
        assert_eq!(
            form.request(Some(root), read_only()),
            Err(IoValidation::Write(WriteBlock::ProfileReadOnly))
        );
        assert_eq!(
            form.request(Some(root), historical()),
            Err(IoValidation::Write(WriteBlock::Historical(4)))
        );
        assert!(form.request(Some(root), writable()).is_ok());
        assert!(form.request(Some(Path::new("/other")), read_only()).is_ok());
        assert_eq!(form.target_extension(), "lance");
    }

    #[test]
    fn media_storage_must_be_chosen_before_scanning_and_importing() {
        let mut form = MediaForm {
            folder: "/photos".into(),
            ..MediaForm::default()
        };
        assert_eq!(form.storage, None);
        assert_eq!(
            form.scan_request(),
            Err(IoValidation::StorageChoiceRequired)
        );
        assert_eq!(
            form.import_plan(Some(3), writable()),
            Err(IoValidation::StorageChoiceRequired)
        );
        form.storage = Some(MediaStorage::UriReference);
        assert_eq!(
            form.scan_request().unwrap().folder,
            PathBuf::from("/photos")
        );
        form.folder = " ".into();
        assert_eq!(form.scan_request(), Err(IoValidation::FolderRequired));
    }

    #[test]
    fn media_import_needs_a_scan_entries_a_table_and_write_access() {
        let form = MediaForm {
            folder: "/photos".into(),
            storage: Some(MediaStorage::EmbeddedBytes),
            include_unrecognized: false,
            table: "photos".into(),
        };
        assert_eq!(
            form.import_plan(None, writable()),
            Err(IoValidation::ScanRequired)
        );
        assert_eq!(
            form.import_plan(Some(0), writable()),
            Err(IoValidation::ManifestEmpty)
        );
        assert_eq!(
            form.import_plan(Some(2), read_only()),
            Err(IoValidation::Write(WriteBlock::ProfileReadOnly))
        );
        assert_eq!(
            form.import_plan(Some(2), historical()),
            Err(IoValidation::Write(WriteBlock::Historical(4)))
        );
        let plan = form.import_plan(Some(2), writable()).unwrap();
        assert_eq!(plan.storage, MediaStorage::EmbeddedBytes);
        assert_eq!(plan.table, "photos");
        let bad = MediaForm {
            table: "a/b".into(),
            ..form
        };
        assert_eq!(
            bad.import_plan(Some(2), writable()),
            Err(IoValidation::TableInvalid)
        );
    }

    #[test]
    fn chunked_import_lands_next_to_its_source_and_needs_write_access() {
        let form = ChunkedForm {
            source: "/data/big.csv".into(),
            format: TransferFormat::Csv,
            table: "big".into(),
        };
        assert_eq!(
            form.request(read_only()),
            Err(IoValidation::Write(WriteBlock::ProfileReadOnly))
        );
        let request = form.request(writable()).unwrap();
        assert_eq!(request.root(), PathBuf::from("/data"));
        assert_eq!(request.destination(), PathBuf::from("/data/big.lance"));
        assert_eq!(form.recovery_root(), Some(PathBuf::from("/data")));
        let empty = ChunkedForm::default();
        assert_eq!(empty.request(writable()), Err(IoValidation::SourceRequired));
        assert_eq!(empty.recovery_root(), None);
    }

    #[test]
    fn recovery_shows_only_the_actions_the_backend_offers() {
        let discard_only = partial(vec![RecoveryAction::Discard]);
        let offered = offered_actions(&discard_only, writable());
        assert_eq!(
            offered,
            vec![OfferedAction {
                action: RecoveryAction::Discard,
                enabled: true
            }]
        );

        let all = partial(vec![
            RecoveryAction::Discard,
            RecoveryAction::Resume,
            RecoveryAction::Publish,
        ]);
        let actions = offered_actions(&all, writable())
            .into_iter()
            .map(|offered| offered.action)
            .collect::<Vec<_>>();
        assert_eq!(
            actions,
            vec![
                RecoveryAction::Resume,
                RecoveryAction::Publish,
                RecoveryAction::Discard
            ]
        );
        assert!(
            offered_actions(&all, read_only())
                .iter()
                .all(|offered| !offered.enabled)
        );
        assert!(offered_actions(&partial(Vec::new()), writable()).is_empty());
    }

    #[test]
    fn resume_needs_a_recorded_source_with_a_known_format() {
        let mut run = partial(vec![RecoveryAction::Resume]);
        let request = resume_request(&run).unwrap();
        assert_eq!(request.format, TransferFormat::Csv);
        assert_eq!(request.table, "items");
        run.source_path = Some(PathBuf::from("/data/items.bin"));
        assert_eq!(resume_request(&run), None);
        assert!(!offered_actions(&run, writable())[0].enabled);
        run.source_path = None;
        assert_eq!(resume_request(&run), None);
    }

    #[test]
    fn discard_needs_a_second_click_on_the_same_run() {
        let mut confirmation = DiscardConfirmation::default();
        assert!(!confirmation.confirm("run-1"));
        confirmation.request("run-1");
        assert!(confirmation.is_pending("run-1"));
        assert!(!confirmation.confirm("run-2"));
        assert!(confirmation.confirm("run-1"));
        assert!(!confirmation.is_pending("run-1"));
        confirmation.request("run-2");
        confirmation.clear();
        assert!(!confirmation.confirm("run-2"));
    }

    #[test]
    fn code_export_rejects_lance_to_lance_and_keeps_the_formats() {
        let mut form = CodeForm::default();
        let recipe = form.recipe().unwrap();
        assert_eq!(recipe.source_format, DatasetFormat::Lance);
        assert_eq!(recipe.target_format, RecipeFormat::Parquet);
        assert_eq!(recipe.columns, None);
        form.target_format = RecipeFormat::Lance;
        assert_eq!(form.recipe(), Err(IoValidation::LanceToLance));
        form.source_format = DatasetFormat::Parquet;
        assert!(form.recipe().is_ok());
    }

    #[test]
    fn formats_follow_file_extensions_and_every_phase_has_a_label() {
        assert_eq!(
            format_for_path(Path::new("a.JSONL")),
            Some(TransferFormat::JsonLines)
        );
        assert_eq!(
            format_for_path(Path::new("a.parquet")),
            Some(TransferFormat::Parquet)
        );
        assert_eq!(format_for_path(Path::new("a")), None);
        let phases = [
            TransferPhase::Inspect,
            TransferPhase::Import,
            TransferPhase::Export,
            TransferPhase::Convert,
            TransferPhase::Validate,
        ];
        let keys = phases.map(phase_key);
        let unique = keys.iter().collect::<std::collections::BTreeSet<_>>();
        assert_eq!(unique.len(), phases.len());
        let tools = IoSection::ALL.map(IoSection::label_key);
        let unique = tools.iter().collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            unique.len(),
            IoSection::ALL.len(),
            "each tool has its own name"
        );
    }
}
