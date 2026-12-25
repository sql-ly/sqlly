//! Candidate index rehearsal on disposable copies.
//!
//! Each candidate gets its own copy of the table inside a workspace the user
//! chose. The index is built on the copy through the reviewed catalog flow,
//! benchmarked there, and the source dataset is fingerprinted before and after
//! so the report can prove it was not touched. Nothing here writes to the
//! source; building the winning index for real stays a separate, approved
//! catalog action.

use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use serde::{Deserialize, Serialize};
use sqlly_lance::ddl::{ApprovedCatalogAction, CatalogIntent, CatalogReceipt, IndexBuildSpec};
use sqlly_lance::{CancellationToken, LanceAdapter, LanceError};

use super::fragments::{dataset_directory, directory_bytes};
use super::run::frontier_point;
use super::{
    FrontierEntry, IndexLabError, IndexLabMode, IndexLabReport, IndexLabRequest,
    IndexLabRunControl, compare_frontier, run_index_lab,
};

pub const MAX_CANDIDATES: usize = 8;
pub const DEFAULT_CANDIDATE_CAPACITY_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const THROUGHPUT_SAMPLE_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateIndexSpec {
    pub id: String,
    pub column: String,
    pub name: Option<String>,
    pub spec: IndexBuildSpec,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CandidateBuildRequest {
    pub table: String,
    /// A directory the user chose; it must be absent or empty and must not
    /// overlap the source dataset.
    pub workspace: PathBuf,
    /// Upper bound on bytes copied across all candidates.
    pub capacity_limit_bytes: u64,
    pub candidates: Vec<CandidateIndexSpec>,
    /// Benchmark to run on each copy. Its `version` must be the source head
    /// (or `None`): candidate indexes are built on the head of the copy.
    pub benchmark: IndexLabRequest,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CandidateCostPreview {
    pub table: String,
    pub source_version: u64,
    /// Measured by walking the dataset directory.
    pub source_bytes: u64,
    pub source_files: u64,
    pub copies: usize,
    pub total_copy_bytes: u64,
    pub capacity_limit_bytes: u64,
    pub within_capacity: bool,
    /// Bytes per second measured by copying a sample file into the
    /// workspace; `None` when the dataset had no file to sample.
    pub measured_copy_bytes_per_second: Option<f64>,
    pub sample_bytes_copied: u64,
    /// Estimate: total bytes divided by the measured sample throughput.
    pub estimated_copy_seconds: Option<f64>,
    pub caveats: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceFingerprint {
    pub files: u64,
    pub bytes: u64,
    /// Order-independent hash over relative path, length and modification
    /// time of every file.
    pub digest: u64,
    pub head_version: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CandidateOutcome {
    pub candidate: CandidateIndexSpec,
    pub copy_root: PathBuf,
    pub copy_seconds: f64,
    pub build_seconds: Option<f64>,
    #[serde(default)]
    pub index_size_bytes: Option<u64>,
    pub receipt: Option<CatalogReceipt>,
    pub report: Option<IndexLabReport>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CandidateComparison {
    pub workspace: PathBuf,
    pub preview: CandidateCostPreview,
    pub source_before: SourceFingerprint,
    pub source_after: SourceFingerprint,
    pub source_unchanged: bool,
    pub outcomes: Vec<CandidateOutcome>,
    /// Frontier over every candidate's approximate configurations, with ids
    /// `<candidate id>/<configuration id>`. Failed candidates are absent and
    /// counted in `failed_candidates`.
    pub frontier: Vec<FrontierEntry>,
    pub failed_candidates: usize,
    pub caveats: Vec<String>,
}

fn invalid(message: impl Into<String>) -> IndexLabError {
    IndexLabError::InvalidInput(message.into())
}

fn validate_request(request: &CandidateBuildRequest, source: &Path) -> Result<(), IndexLabError> {
    if request.candidates.is_empty() || request.candidates.len() > MAX_CANDIDATES {
        return Err(invalid(format!(
            "choose 1..={MAX_CANDIDATES} candidate indexes"
        )));
    }
    let mut ids = std::collections::BTreeSet::new();
    for candidate in &request.candidates {
        if candidate.id.trim().is_empty()
            || candidate.id.contains(['/', '\\'])
            || !ids.insert(candidate.id.as_str())
        {
            return Err(invalid(format!(
                "candidate id `{}` must be unique, nonempty and contain no slashes",
                candidate.id
            )));
        }
    }
    if request.capacity_limit_bytes == 0 {
        return Err(invalid("the capacity limit must be positive"));
    }
    if request.benchmark.table != request.table {
        return Err(invalid("the benchmark must target the same table"));
    }
    let workspace = &request.workspace;
    if !workspace.is_absolute()
        || workspace
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(invalid("choose an absolute workspace path without `..`"));
    }
    let source = std::fs::canonicalize(source).map_err(|err| invalid(err.to_string()))?;
    let resolved = if workspace.exists() {
        let resolved = std::fs::canonicalize(workspace).map_err(|err| invalid(err.to_string()))?;
        let empty = std::fs::read_dir(&resolved)
            .map_err(|err| invalid(err.to_string()))?
            .next()
            .is_none();
        if !empty {
            return Err(invalid(
                "the candidate workspace must be empty or not exist yet",
            ));
        }
        resolved
    } else {
        canonical_prefix(workspace)?
    };
    if resolved.starts_with(&source) || source.starts_with(&resolved) {
        return Err(invalid(
            "the candidate workspace must not be inside the dataset or contain it",
        ));
    }
    Ok(())
}

/// Canonicalizes the deepest existing ancestor and re-appends the rest, so a
/// not-yet-created workspace compares correctly against canonical paths.
fn canonical_prefix(path: &Path) -> Result<PathBuf, IndexLabError> {
    let mut existing = path;
    let mut rest = Vec::new();
    while !existing.exists() {
        let Some(parent) = existing.parent() else {
            return Err(invalid("the workspace has no existing parent directory"));
        };
        rest.push(
            existing
                .file_name()
                .map(|n| n.to_owned())
                .unwrap_or_default(),
        );
        existing = parent;
    }
    let mut resolved = std::fs::canonicalize(existing).map_err(|err| invalid(err.to_string()))?;
    for component in rest.into_iter().rev() {
        resolved.push(component);
    }
    Ok(resolved)
}

pub async fn preview_candidate_cost(
    adapter: &LanceAdapter,
    request: &CandidateBuildRequest,
    cancellation: &CancellationToken,
) -> Result<CandidateCostPreview, IndexLabError> {
    let source = dataset_directory(adapter, &request.table)?;
    let check_source = source.clone();
    let check_request = request.clone();
    blocking(move || validate_request(&check_request, &check_source)).await??;
    let schema = adapter
        .schema(&request.table, None, cancellation)
        .await
        .map_err(IndexLabError::Resolve)?;
    if let Some(version) = request.benchmark.version
        && version != schema.resolved_version
    {
        return Err(invalid(format!(
            "candidate indexes are built on the head version {}, not version {version}",
            schema.resolved_version
        )));
    }
    let copies = request.candidates.len();
    let limit = request.capacity_limit_bytes;
    let workspace = request.workspace.clone();
    let walk_source = source.clone();
    let (bytes, files, over, sample) = blocking(move || {
        let scan = directory_bytes(&walk_source, limit).map_err(|err| invalid(err.to_string()))?;
        let sample = if scan.exceeded {
            None
        } else if let Some((largest, _)) = scan.largest_file {
            measure_copy_throughput(&largest, &workspace)?
        } else {
            None
        };
        Ok::<_, IndexLabError>((scan.bytes, scan.files, scan.exceeded, sample))
    })
    .await??;
    let total = bytes.saturating_mul(copies as u64);
    let within = !over && total <= limit;
    let mut caveats = vec![
        "Sizes are measured from the dataset directory. Index build time is not estimated; it is measured when each candidate is built.".to_owned(),
    ];
    if over {
        caveats
            .push("Measurement stopped once the dataset exceeded the capacity limit.".to_owned());
    }
    // The copy-time caveat (sample size, caching, disk load) is the app's
    // to word: it has `sample_bytes_copied` and the user's language.
    let (throughput, sample_bytes) = match sample {
        Some((sample_bytes, seconds)) if seconds > 0.0 => {
            (Some(sample_bytes as f64 / seconds), sample_bytes)
        }
        _ => (None, 0),
    };
    Ok(CandidateCostPreview {
        table: request.table.clone(),
        source_version: schema.resolved_version,
        source_bytes: bytes,
        source_files: files,
        copies,
        total_copy_bytes: total,
        capacity_limit_bytes: limit,
        within_capacity: within,
        measured_copy_bytes_per_second: throughput,
        sample_bytes_copied: sample_bytes,
        estimated_copy_seconds: throughput.map(|bps| total as f64 / bps),
        caveats,
    })
}

/// Copies `file` (capped) into a scratch file in the workspace and times it,
/// then removes the scratch file.
fn measure_copy_throughput(
    file: &Path,
    workspace: &Path,
) -> Result<Option<(u64, f64)>, IndexLabError> {
    std::fs::create_dir_all(workspace).map_err(|err| invalid(err.to_string()))?;
    let scratch = workspace.join(".sqlly-copy-sample");
    let started = Instant::now();
    let copied = (|| -> std::io::Result<u64> {
        let mut reader = std::io::Read::take(std::fs::File::open(file)?, THROUGHPUT_SAMPLE_BYTES);
        let mut writer = std::fs::File::create(&scratch)?;
        let copied = std::io::copy(&mut reader, &mut writer)?;
        writer.sync_all()?;
        Ok(copied)
    })();
    let seconds = started.elapsed().as_secs_f64();
    let _ = std::fs::remove_file(&scratch);
    let copied = copied.map_err(|err| invalid(err.to_string()))?;
    Ok(Some((copied, seconds)))
}

pub async fn compare_candidate_indexes(
    adapter: &LanceAdapter,
    request: &CandidateBuildRequest,
    control: &IndexLabRunControl,
) -> Result<CandidateComparison, IndexLabError> {
    let cancellation = control.cancellation.clone();
    let preview = preview_candidate_cost(adapter, request, &cancellation).await?;
    if !preview.within_capacity {
        return Err(invalid(format!(
            "copying {} candidate(s) needs {} bytes, over the {}-byte capacity limit",
            preview.copies, preview.total_copy_bytes, preview.capacity_limit_bytes
        )));
    }
    let source = dataset_directory(adapter, &request.table)?;
    let source_before = fingerprint(adapter, &request.table, &source, &cancellation).await?;

    let mut outcomes = Vec::with_capacity(request.candidates.len());
    for (index, candidate) in request.candidates.iter().enumerate() {
        if cancellation.is_cancelled() {
            return Err(IndexLabError::Resolve(LanceError::Cancelled));
        }
        let copy_root = request.workspace.join(format!("candidate-{index}"));
        outcomes.push(run_candidate(&source, &copy_root, request, candidate, control).await);
    }

    let source_after = fingerprint(adapter, &request.table, &source, &cancellation).await?;
    let mut points = Vec::new();
    let mut failed_candidates = 0;
    for outcome in &outcomes {
        let Some(report) = &outcome.report else {
            failed_candidates += 1;
            continue;
        };
        for configuration in &report.configurations {
            if configuration.configuration.mode != IndexLabMode::Approximate {
                continue;
            }
            let mut point = frontier_point(configuration, report.frontier_policy);
            point.configuration_id = format!("{}/{}", outcome.candidate.id, point.configuration_id);
            points.push(point);
        }
    }
    let mut caveats = vec![
        "Each candidate ran on its own copy; recall is measured against exact search on that same copy.".to_owned(),
        "Latency on copies can differ from the original location's storage.".to_owned(),
    ];
    if failed_candidates > 0 {
        caveats.push(format!(
            "{failed_candidates} candidate(s) failed and are excluded from the frontier."
        ));
    }
    Ok(CandidateComparison {
        workspace: request.workspace.clone(),
        preview,
        source_unchanged: source_before == source_after,
        source_before,
        source_after,
        outcomes,
        frontier: compare_frontier(&points),
        failed_candidates,
        caveats,
    })
}

async fn run_candidate(
    source: &Path,
    copy_root: &Path,
    request: &CandidateBuildRequest,
    candidate: &CandidateIndexSpec,
    control: &IndexLabRunControl,
) -> CandidateOutcome {
    let mut outcome = CandidateOutcome {
        candidate: candidate.clone(),
        copy_root: copy_root.to_path_buf(),
        copy_seconds: 0.0,
        build_seconds: None,
        index_size_bytes: None,
        receipt: None,
        report: None,
        error: None,
    };
    let started = Instant::now();
    let destination = copy_root.join(format!("{}.lance", request.table));
    let from = source.to_path_buf();
    let token = control.cancellation.clone();
    let copied = blocking(move || copy_directory(&from, &destination, &token)).await;
    outcome.copy_seconds = started.elapsed().as_secs_f64();
    if let Err(err) = copied.and_then(|r| r) {
        outcome.error = Some(err.to_string());
        return outcome;
    }
    let cancellation = &control.cancellation;
    let built = async {
        let writable = LanceAdapter::open_writable_embedded(copy_root, true).await?;
        let preview = writable
            .preview_catalog_action(
                CatalogIntent::CreateIndex {
                    table: request.table.clone(),
                    column: candidate.column.clone(),
                    name: candidate.name.clone(),
                    spec: candidate.spec.clone(),
                },
                cancellation,
            )
            .await?;
        let build_started = Instant::now();
        let receipt = writable
            .commit_catalog_action(
                ApprovedCatalogAction {
                    preview_id: preview.preview_id,
                    operation_hash: preview.operation_hash,
                },
                cancellation,
            )
            .await?;
        Ok::<_, LanceError>((receipt, build_started.elapsed().as_secs_f64()))
    }
    .await;
    let (receipt, build_seconds) = match built {
        Ok(built) => built,
        Err(err) => {
            outcome.error = Some(err.to_string());
            return outcome;
        }
    };
    outcome.receipt = Some(receipt);
    outcome.build_seconds = Some(build_seconds);
    let indices_dir = copy_root
        .join(format!("{}.lance", request.table))
        .join("_indices");
    outcome.index_size_bytes = blocking(move || measure_directory_bytes(&indices_dir))
        .await
        .ok();
    let reader = match LanceAdapter::open_embedded(copy_root).await {
        Ok(reader) => reader,
        Err(err) => {
            outcome.error = Some(err.to_string());
            return outcome;
        }
    };
    let mut benchmark = request.benchmark.clone();
    benchmark.version = None;
    match run_index_lab(&reader, &benchmark, control).await {
        Ok(report) => outcome.report = Some(report),
        Err(err) => outcome.error = Some(err.to_string()),
    }
    outcome
}

fn measure_directory_bytes(dir: &Path) -> u64 {
    if !dir.exists() {
        return 0;
    }
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(path) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&path) else {
            continue;
        };
        for entry in entries.flatten() {
            let entry_path = entry.path();
            if let Ok(meta) = entry.metadata() {
                if meta.is_dir() {
                    stack.push(entry_path);
                } else {
                    total = total.saturating_add(meta.len());
                }
            }
        }
    }
    total
}

fn copy_directory(
    source: &Path,
    destination: &Path,
    cancellation: &CancellationToken,
) -> Result<(), IndexLabError> {
    std::fs::create_dir_all(destination).map_err(|err| invalid(err.to_string()))?;
    for entry in std::fs::read_dir(source).map_err(|err| invalid(err.to_string()))? {
        if cancellation.is_cancelled() {
            return Err(IndexLabError::Resolve(LanceError::Cancelled));
        }
        let entry = entry.map_err(|err| invalid(err.to_string()))?;
        let file_type = entry.file_type().map_err(|err| invalid(err.to_string()))?;
        if file_type.is_symlink() {
            continue;
        }
        let target = destination.join(entry.file_name());
        if file_type.is_dir() {
            copy_directory(&entry.path(), &target, cancellation)?;
        } else if file_type.is_file() {
            std::fs::copy(entry.path(), &target).map_err(|err| invalid(err.to_string()))?;
        }
    }
    Ok(())
}

async fn fingerprint(
    adapter: &LanceAdapter,
    table: &str,
    source: &Path,
    cancellation: &CancellationToken,
) -> Result<SourceFingerprint, IndexLabError> {
    let head = adapter
        .versions(table, cancellation)
        .await
        .map_err(IndexLabError::Resolve)?
        .resolved_version;
    let root = source.to_path_buf();
    let (files, bytes, digest) = blocking(move || directory_digest(&root)).await??;
    Ok(SourceFingerprint {
        files,
        bytes,
        digest,
        head_version: head,
    })
}

fn directory_digest(root: &Path) -> Result<(u64, u64, u64), IndexLabError> {
    let mut files = 0u64;
    let mut bytes = 0u64;
    let mut digest = 0u64;
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).map_err(|err| invalid(err.to_string()))? {
            let entry = entry.map_err(|err| invalid(err.to_string()))?;
            let file_type = entry.file_type().map_err(|err| invalid(err.to_string()))?;
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                pending.push(entry.path());
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            let meta = entry.metadata().map_err(|err| invalid(err.to_string()))?;
            let relative = entry.path();
            let relative = relative.strip_prefix(root).unwrap_or(&relative);
            let modified = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos() as u64);
            let mut h: u64 = 0xcbf2_9ce4_8422_2325;
            for byte in relative.to_string_lossy().bytes() {
                h = (h ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
            }
            h = (h ^ meta.len()).wrapping_mul(0x0100_0000_01b3);
            h = (h ^ modified).wrapping_mul(0x0100_0000_01b3);
            // Wrapping sum keeps the digest independent of directory order.
            digest = digest.wrapping_add(h);
            files += 1;
            bytes += meta.len();
        }
    }
    Ok((files, bytes, digest))
}

/// Removes a workspace this module created. Refuses anything that does not
/// look like one (no `candidate-N` children) so a mistyped path is never
/// deleted wholesale.
pub fn discard_candidate_workspace(workspace: &Path) -> std::io::Result<()> {
    let Ok(entries) = std::fs::read_dir(workspace) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("candidate-") && entry.path().is_dir() {
            std::fs::remove_dir_all(entry.path())?;
        }
    }
    match std::fs::remove_dir(workspace) {
        Err(err) if err.kind() == std::io::ErrorKind::DirectoryNotEmpty => Ok(()),
        other => other,
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, IndexLabError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|err| invalid(format!("background worker failed: {err}")))
}
