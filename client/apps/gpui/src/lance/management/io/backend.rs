//! Backend for the Convert and import tab. Every call runs on the shared
//! tokio runtime from a background thread, honors its cancellation token and
//! reports progress through a [`ProgressCell`] the panel reads while it
//! repaints.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use sqlly_core::{ConnectionProfile, DatabaseType};
use sqlly_lance::CancellationToken;
use sqlly_lance::transfer::{
    self, ChunkedImportOptions, ChunkedImportReport, ConversionReport, ConvertOptions,
    ImportInspectionOptions, ImportReview, MAX_TRANSFER_FILE_BYTES, MediaFolderOptions,
    MediaManifest, MediaStorage, PartialImport, RejectionPolicy, TransferProgress,
};

use super::model::{ChunkedImportRequest, ConvertRequest, MediaImportPlan, MediaScanRequest};
use crate::lance::management_backend::{DetectedClass, ManagementError, ManagementResult};
use crate::lance::management_model::WritePermission;

/// The latest progress a running call reported; `None` until it reports.
pub(crate) type ProgressCell = Arc<Mutex<Option<TransferProgress>>>;

/// Rows per media manifest batch; embedded bytes are also capped per batch.
const MEDIA_BATCH_ROWS: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MediaImportReceipt {
    pub table: String,
    pub dataset: PathBuf,
    pub storage: MediaStorage,
    pub rows: u64,
}

#[async_trait::async_trait]
pub(crate) trait LanceIoBackend: Send + Sync + 'static {
    /// The local directory new datasets for this connection are created in,
    /// or `None` for a remote connection.
    fn connection_root(&self) -> Option<PathBuf>;

    async fn convert(
        &self,
        request: ConvertRequest,
        progress: ProgressCell,
        cancellation: CancellationToken,
    ) -> ManagementResult<ConversionReport>;

    async fn scan_media(
        &self,
        request: MediaScanRequest,
        progress: ProgressCell,
        cancellation: CancellationToken,
    ) -> ManagementResult<MediaManifest>;

    async fn import_media(
        &self,
        manifest: Arc<MediaManifest>,
        plan: MediaImportPlan,
        progress: ProgressCell,
        cancellation: CancellationToken,
    ) -> ManagementResult<MediaImportReceipt>;

    /// Starts (`run_id: None`) or resumes a chunked import.
    async fn chunked_import(
        &self,
        request: ChunkedImportRequest,
        run_id: Option<String>,
        progress: ProgressCell,
        cancellation: CancellationToken,
    ) -> ManagementResult<ChunkedImportReport>;

    async fn list_partial_imports(
        &self,
        root: PathBuf,
        cancellation: CancellationToken,
    ) -> ManagementResult<Vec<PartialImport>>;

    async fn discard_partial_import(
        &self,
        root: PathBuf,
        run_id: String,
        cancellation: CancellationToken,
    ) -> ManagementResult<()>;

    async fn publish_partial_import(
        &self,
        root: PathBuf,
        run_id: String,
        cancellation: CancellationToken,
    ) -> ManagementResult<PathBuf>;
}

pub(crate) type SharedIoBackend = Arc<dyn LanceIoBackend>;

pub(crate) struct NativeIoBackend {
    profile: ConnectionProfile,
    permission: WritePermission,
}

impl NativeIoBackend {
    pub(crate) fn new(profile: ConnectionProfile, checkout_version: Option<u64>) -> Self {
        let permission = WritePermission::from_profile(&profile, checkout_version);
        Self {
            profile,
            permission,
        }
    }

    /// Every write repeats the panel's read-only check, so a stale panel can
    /// never write through a read-only profile or a historical checkout.
    fn require_writable(&self) -> ManagementResult<()> {
        if let Some(version) = self.permission.historical_checkout {
            return Err(ManagementError::detected_message(
                DetectedClass::PermissionDenied,
                crate::localization::deferred(
                    "lance.io.error_historical_checkout_read_only",
                    &[("version", version.to_string())],
                ),
            ));
        }
        if !self.permission.context_allows_writes() {
            return Err(ManagementError::detected(
                DetectedClass::PermissionDenied,
                "lance.io.error_connection_read_only",
            ));
        }
        Ok(())
    }
}

/// The local directory a Lance profile's datasets live in: the database
/// directory for embedded LanceDB, the folder holding the dataset for a raw
/// `.lance` profile. Remote locations have none.
pub(crate) fn profile_root(profile: &ConnectionProfile) -> Option<PathBuf> {
    let server = profile.server.trim();
    if server.is_empty() || server.contains("://") {
        return None;
    }
    let path = Path::new(server);
    match profile.database_type {
        DatabaseType::LanceDb => Some(path.to_path_buf()),
        DatabaseType::Lance => path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf),
        _ => None,
    }
}

fn check_cancelled(cancellation: &CancellationToken) -> ManagementResult<()> {
    if cancellation.is_cancelled() {
        Err(ManagementError::Cancelled)
    } else {
        Ok(())
    }
}

fn reporter(cell: &ProgressCell) -> impl FnMut(TransferProgress) + Send + use<> {
    let cell = cell.clone();
    move |progress| {
        if let Ok(mut slot) = cell.lock() {
            *slot = Some(progress);
        }
    }
}

/// The deepest folder that holds both paths, used as the approved root of a
/// conversion the user pointed at two explicit locations.
fn common_root(source: &Path, target: &Path) -> ManagementResult<PathBuf> {
    let canonical = |path: &Path| {
        std::fs::canonicalize(path)
            .map_err(|error| ManagementError::invalid_input(format!("{}: {error}", path.display())))
    };
    let source = canonical(source)?;
    let target_parent = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let target_parent = canonical(target_parent)?;
    let mut root = PathBuf::new();
    for (left, right) in source.components().zip(target_parent.components()) {
        if left != right {
            break;
        }
        root.push(left);
    }
    if root.as_os_str().is_empty() {
        return Err(ManagementError::detected(
            DetectedClass::InvalidInput,
            "lance.io.error_no_common_folder",
        ));
    }
    Ok(root)
}

#[async_trait::async_trait]
impl LanceIoBackend for NativeIoBackend {
    fn connection_root(&self) -> Option<PathBuf> {
        profile_root(&self.profile)
    }

    async fn convert(
        &self,
        request: ConvertRequest,
        progress: ProgressCell,
        cancellation: CancellationToken,
    ) -> ManagementResult<ConversionReport> {
        check_cancelled(&cancellation)?;
        let root = common_root(&request.source, &request.target)?;
        if let Some(connection) = self.connection_root()
            && let Ok(connection) = std::fs::canonicalize(connection)
        {
            let target_parent = request
                .target
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            if std::fs::canonicalize(target_parent)
                .is_ok_and(|parent| parent.starts_with(&connection))
            {
                self.require_writable()?;
            }
        }
        let options = ConvertOptions {
            max_file_bytes: MAX_TRANSFER_FILE_BYTES,
            ..ConvertOptions::default()
        };
        transfer::convert_dataset(
            &root,
            &request.source,
            request.source_format,
            &request.target,
            request.target_format,
            options,
            &cancellation,
            reporter(&progress),
        )
        .await
        .map_err(ManagementError::from_lance)
    }

    async fn scan_media(
        &self,
        request: MediaScanRequest,
        progress: ProgressCell,
        cancellation: CancellationToken,
    ) -> ManagementResult<MediaManifest> {
        check_cancelled(&cancellation)?;
        let options = MediaFolderOptions {
            include_unrecognized: request.include_unrecognized,
            ..MediaFolderOptions::default()
        };
        transfer::scan_media_folder(&request.folder, options, &cancellation, reporter(&progress))
            .map_err(ManagementError::from_lance)
    }

    async fn import_media(
        &self,
        manifest: Arc<MediaManifest>,
        plan: MediaImportPlan,
        progress: ProgressCell,
        cancellation: CancellationToken,
    ) -> ManagementResult<MediaImportReceipt> {
        self.require_writable()?;
        check_cancelled(&cancellation)?;
        let root = self.connection_root().ok_or_else(|| {
            ManagementError::detected(
                DetectedClass::Unsupported,
                "lance.io.error_media_import_needs_local_dir",
            )
        })?;
        let dataset_name = format!("{}.lance", plan.table);
        let batches = transfer::media_manifest_batches(
            &manifest,
            plan.storage,
            MEDIA_BATCH_ROWS,
            transfer::DEFAULT_MEDIA_BATCH_BYTES,
            &cancellation,
        )
        .map_err(ManagementError::from_lance)?;
        let schema = batches.schema();
        let report = transfer::write_batches_to_lance(
            &root,
            &dataset_name,
            schema,
            futures::stream::iter(batches),
            transfer::DEFAULT_CONVERT_MAX_ROWS,
            &cancellation,
            reporter(&progress),
        )
        .await
        .map_err(ManagementError::from_lance)?;
        if report.status == transfer::ExportStatus::Cancelled {
            return Err(ManagementError::Cancelled);
        }
        if !report.is_complete() {
            return Err(ManagementError::detected_message(
                DetectedClass::Failed,
                crate::localization::deferred(
                    "lance.io.error_media_import_stopped",
                    &[
                        ("rows", report.rows.to_string()),
                        ("status", format!("{:?}", report.status)),
                    ],
                ),
            ));
        }
        Ok(MediaImportReceipt {
            dataset: report.output.unwrap_or_else(|| root.join(&dataset_name)),
            table: plan.table,
            storage: plan.storage,
            rows: report.rows,
        })
    }

    async fn chunked_import(
        &self,
        request: ChunkedImportRequest,
        run_id: Option<String>,
        progress: ProgressCell,
        cancellation: CancellationToken,
    ) -> ManagementResult<ChunkedImportReport> {
        self.require_writable()?;
        check_cancelled(&cancellation)?;
        let root = request.root();
        let file = request.source.file_name().ok_or_else(|| {
            ManagementError::detected(
                DetectedClass::InvalidInput,
                "lance.io.error_import_source_not_file",
            )
        })?;
        let inspection = transfer::inspect_import(
            &root,
            file,
            request.format,
            ImportInspectionOptions {
                max_file_bytes: MAX_TRANSFER_FILE_BYTES,
                ..ImportInspectionOptions::default()
            },
            &cancellation,
            reporter(&progress),
        )
        .map_err(ManagementError::from_lance)?;
        let mapping = inspection.identity_mapping();
        let review = |schema| {
            inspection
                .clone()
                .review(ImportReview {
                    table: request.table.clone(),
                    schema,
                    mapping: mapping.clone(),
                    rejection_policy: RejectionPolicy::QuarantineRows,
                })
                .map_err(ManagementError::from_lance)
        };
        let schema = inspection
            .schema_with_vectors(&cancellation)
            .map_err(ManagementError::from_lance)?;
        let mut reviewed = review(schema)?;
        // Imports started before vector columns were recognized kept them as text.
        if let Some(run_id) = &run_id
            && !transfer::review_matches_run(&reviewed, run_id)
                .map_err(ManagementError::from_lance)?
        {
            reviewed = review(inspection.suggested_schema.clone())?;
        }
        let options = ChunkedImportOptions::default();
        let report = match run_id {
            None => {
                transfer::start_chunked_import(
                    &reviewed,
                    options,
                    &cancellation,
                    reporter(&progress),
                )
                .await
            }
            Some(run_id) => {
                transfer::resume_chunked_import(
                    &reviewed,
                    &run_id,
                    options,
                    &cancellation,
                    reporter(&progress),
                )
                .await
            }
        };
        report.map_err(ManagementError::from_lance)
    }

    async fn list_partial_imports(
        &self,
        root: PathBuf,
        cancellation: CancellationToken,
    ) -> ManagementResult<Vec<PartialImport>> {
        check_cancelled(&cancellation)?;
        transfer::list_partial_imports(root).map_err(ManagementError::from_lance)
    }

    async fn discard_partial_import(
        &self,
        root: PathBuf,
        run_id: String,
        cancellation: CancellationToken,
    ) -> ManagementResult<()> {
        self.require_writable()?;
        check_cancelled(&cancellation)?;
        transfer::discard_partial_import(root, &run_id).map_err(ManagementError::from_lance)
    }

    async fn publish_partial_import(
        &self,
        root: PathBuf,
        run_id: String,
        cancellation: CancellationToken,
    ) -> ManagementResult<PathBuf> {
        self.require_writable()?;
        check_cancelled(&cancellation)?;
        transfer::publish_partial_import(root, &run_id)
            .await
            .map_err(ManagementError::from_lance)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(database_type: DatabaseType, server: &str) -> ConnectionProfile {
        let mut profile = ConnectionProfile::sql_login(
            "local-lance",
            server,
            "",
            sqlly_core::SecretRef {
                provider: sqlly_core::SecretProvider::InMemory,
                key: String::new(),
            },
        );
        profile.database_type = database_type;
        profile
    }

    #[test]
    fn new_datasets_land_beside_a_raw_dataset_or_inside_a_lancedb_directory() {
        assert_eq!(
            profile_root(&profile(DatabaseType::Lance, "/data/items.lance")),
            Some(PathBuf::from("/data"))
        );
        assert_eq!(
            profile_root(&profile(DatabaseType::LanceDb, "/data/db")),
            Some(PathBuf::from("/data/db"))
        );
        assert_eq!(
            profile_root(&profile(DatabaseType::LanceDb, "s3://bucket/db")),
            None
        );
    }

    #[test]
    fn writes_are_refused_on_read_only_profiles_and_historical_checkouts() {
        let mut read_only = profile(DatabaseType::LanceDb, "/data/db");
        read_only.block_all_but_select = true;
        assert!(matches!(
            NativeIoBackend::new(read_only, None).require_writable(),
            Err(ManagementError::Detected {
                class: DetectedClass::PermissionDenied,
                ..
            })
        ));
        let mut writable = profile(DatabaseType::LanceDb, "/data/db");
        writable.block_all_but_select = false;
        writable.enforce_read_only = false;
        assert!(
            NativeIoBackend::new(writable.clone(), None)
                .require_writable()
                .is_ok()
        );
        assert!(matches!(
            NativeIoBackend::new(writable, Some(2)).require_writable(),
            Err(ManagementError::Detected {
                class: DetectedClass::PermissionDenied,
                ..
            })
        ));
    }

    #[test]
    fn progress_reports_replace_the_previous_value() {
        let cell: ProgressCell = Arc::default();
        let mut report = reporter(&cell);
        report(TransferProgress {
            phase: transfer::TransferPhase::Convert,
            rows: 5,
            bytes: 10,
            batches: 1,
        });
        report(TransferProgress {
            phase: transfer::TransferPhase::Validate,
            rows: 7,
            bytes: 12,
            batches: 2,
        });
        let latest = cell.lock().unwrap().unwrap();
        assert_eq!(latest.phase, transfer::TransferPhase::Validate);
        assert_eq!(latest.rows, 7);
    }
}
