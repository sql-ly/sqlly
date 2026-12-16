//! Media folder import: walk an approved root, build a manifest of path,
//! SHA-256, magic-byte MIME type, size and image dimensions, then stream it as
//! Arrow batches with either embedded bytes or `file://` URI references.
//!
//! Symlinks are never followed (they are listed in the quarantine report), each
//! opened file is re-resolved and must stay under the canonical root, files are
//! hashed in fixed-size chunks, and embedded bytes are read one bounded batch at
//! a time and re-hashed so a file that changed after the scan is refused.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arrow_array::builder::{LargeBinaryBuilder, StringBuilder, UInt32Builder, UInt64Builder};
use arrow_array::{ArrayRef, RecordBatch};
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use super::paths::canonical_root;
use super::{
    MAX_TRANSFER_BATCH_ROWS, TransferPhase, TransferProgress, TransferWarning, arrow_error,
    invalid, io_error,
};
use crate::error::{LanceError, Result};
use crate::hashing::{decode_hex_32, encode_hex};
use crate::media::{
    DEFAULT_MEDIA_BYTE_LIMIT, MAX_MEDIA_PIXELS, MediaDimensions, MediaKind, detect_media_type,
    enforce_frame_budget, inspect_bytes_with_budget, jpeg_dimensions_from_seekable,
};
use crate::path::sdk_path;

pub const DEFAULT_MEDIA_FOLDER_MAX_FILES: usize = 10_000;
pub const MAX_MEDIA_FOLDER_FILES: usize = 1_000_000;
pub const DEFAULT_MEDIA_FOLDER_MAX_DEPTH: usize = 16;
pub const MAX_MEDIA_FOLDER_DEPTH: usize = 64;
pub const DEFAULT_MEDIA_BATCH_BYTES: u64 = 64 * 1024 * 1024;
pub const DEFAULT_MEDIA_QUARANTINE_DETAILS: usize = 1_000;
/// Multiplier applied to `options.max_files` to cap total visited filesystem
/// entries (accepted + quarantined + directories), preventing unbounded walks
/// on trees full of non-media files.
const MAX_VISITED_ENTRIES_MULTIPLIER: usize = 10;
/// Hard upper bound on visited filesystem entries during a single scan.
const MAX_VISITED_ENTRIES_HARD_CAP: usize = MAX_MEDIA_FOLDER_FILES;
/// Leading bytes kept in memory for type and dimension sniffing; the rest of a
/// file is only streamed through the hasher.
const SNIFF_WINDOW_BYTES: usize = 256 * 1024;
const HASH_CHUNK_BYTES: usize = 64 * 1024;

/// How the media itself is stored in the imported rows. There is no default:
/// the caller must choose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaStorage {
    /// A `bytes` LargeBinary column holds the file contents.
    EmbeddedBytes,
    /// A `uri` column holds an absolute `file://` URI; the bytes stay on disk.
    UriReference,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaFolderOptions {
    pub max_files: usize,
    pub max_depth: usize,
    /// Per-file cap; larger files are quarantined.
    pub max_file_bytes: u64,
    pub max_pixels: u64,
    /// Keep files whose type is not recognized, labelled
    /// `application/octet-stream`. Off by default: they are quarantined.
    pub include_unrecognized: bool,
    pub quarantine_detail_limit: usize,
}

impl Default for MediaFolderOptions {
    fn default() -> Self {
        Self {
            max_files: DEFAULT_MEDIA_FOLDER_MAX_FILES,
            max_depth: DEFAULT_MEDIA_FOLDER_MAX_DEPTH,
            max_file_bytes: DEFAULT_MEDIA_BYTE_LIMIT as u64,
            max_pixels: MAX_MEDIA_PIXELS,
            include_unrecognized: false,
            quarantine_detail_limit: DEFAULT_MEDIA_QUARANTINE_DETAILS,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaManifestEntry {
    /// Root-relative path with `/` separators.
    pub relative_path: String,
    pub sha256: String,
    pub mime: String,
    pub image: Option<MediaKind>,
    pub byte_length: u64,
    pub dimensions: Option<MediaDimensions>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaQuarantineReason {
    SymlinkNotFollowed,
    OutsideRoot,
    SpecialFile,
    DepthLimit,
    NonUtf8Path,
    Unreadable,
    TooLarge,
    UnrecognizedType,
    CorruptImage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaQuarantineEntry {
    pub relative_path: String,
    pub reason: MediaQuarantineReason,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaScanStatus {
    Completed,
    FileLimitReached,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaManifest {
    pub root: PathBuf,
    pub status: MediaScanStatus,
    pub entries: Vec<MediaManifestEntry>,
    pub total_bytes: u64,
    pub quarantined: u64,
    pub quarantine: Vec<MediaQuarantineEntry>,
    pub quarantine_truncated: bool,
    pub warnings: Vec<TransferWarning>,
}

/// Walks `root` (sorted, depth-first) and returns the manifest. Nothing is
/// written; the bytes are only read to hash and sniff them.
pub fn scan_media_folder<F>(
    root: impl AsRef<Path>,
    options: MediaFolderOptions,
    cancellation: &CancellationToken,
    mut progress: F,
) -> Result<MediaManifest>
where
    F: FnMut(TransferProgress),
{
    validate_options(options)?;
    let root = canonical_root(root.as_ref())?;
    let mut manifest = MediaManifest {
        root: root.clone(),
        status: MediaScanStatus::Completed,
        entries: Vec::new(),
        total_bytes: 0,
        quarantined: 0,
        quarantine: Vec::new(),
        quarantine_truncated: false,
        warnings: Vec::new(),
    };
    let max_visited = options
        .max_files
        .saturating_mul(MAX_VISITED_ENTRIES_MULTIPLIER)
        .min(MAX_VISITED_ENTRIES_HARD_CAP);
    let mut visited = 0_usize;
    let mut hash_buf = vec![0_u8; HASH_CHUNK_BYTES];
    let mut head_buf = Vec::new();
    let mut pending = vec![(root.clone(), 0_usize)];
    'walk: while let Some((directory, depth)) = pending.pop() {
        let mut children = match fs::read_dir(&directory) {
            Ok(entries) => entries
                .filter_map(|entry| entry.ok())
                .map(|entry| (entry.file_name(), entry.path()))
                .collect::<Vec<_>>(),
            Err(error) => {
                quarantine(
                    &mut manifest,
                    options,
                    &root,
                    &directory,
                    MediaQuarantineReason::Unreadable,
                    format!("directory could not be listed: {}", error.kind()),
                );
                continue;
            }
        };
        children.sort_by(|left, right| left.0.cmp(&right.0));
        let mut subdirectories = Vec::new();
        for (_, path) in children {
            if cancellation.is_cancelled() {
                manifest.status = MediaScanStatus::Cancelled;
                break 'walk;
            }
            if visited >= max_visited {
                manifest.status = MediaScanStatus::FileLimitReached;
                manifest.warnings.push(TransferWarning::new(
                    "media_scan_limit",
                    format!(
                        "The scan stopped after inspecting {} entries; the manifest is incomplete.",
                        max_visited
                    ),
                ));
                break 'walk;
            }
            visited += 1;
            let Ok(metadata) = fs::symlink_metadata(&path) else {
                quarantine(
                    &mut manifest,
                    options,
                    &root,
                    &path,
                    MediaQuarantineReason::Unreadable,
                    "metadata could not be read".to_owned(),
                );
                continue;
            };
            let file_type = metadata.file_type();
            if file_type.is_symlink() {
                quarantine(
                    &mut manifest,
                    options,
                    &root,
                    &path,
                    MediaQuarantineReason::SymlinkNotFollowed,
                    "symbolic links are never followed".to_owned(),
                );
            } else if file_type.is_dir() {
                if depth + 1 > options.max_depth {
                    quarantine(
                        &mut manifest,
                        options,
                        &root,
                        &path,
                        MediaQuarantineReason::DepthLimit,
                        format!("deeper than {} directory levels", options.max_depth),
                    );
                } else {
                    subdirectories.push((path, depth + 1));
                }
            } else if !file_type.is_file() {
                quarantine(
                    &mut manifest,
                    options,
                    &root,
                    &path,
                    MediaQuarantineReason::SpecialFile,
                    "not a regular file".to_owned(),
                );
            } else {
                if manifest.entries.len() >= options.max_files {
                    manifest.status = MediaScanStatus::FileLimitReached;
                    manifest.warnings.push(TransferWarning::new(
                        "media_file_limit",
                        format!(
                            "The scan stopped after {} files; the manifest is incomplete.",
                            options.max_files
                        ),
                    ));
                    break 'walk;
                }
                match inspect_file(&root, &path, options, &mut hash_buf, &mut head_buf) {
                    Ok(entry) => {
                        manifest.total_bytes += entry.byte_length;
                        manifest.entries.push(entry);
                        progress(TransferProgress {
                            phase: TransferPhase::Inspect,
                            rows: manifest.entries.len() as u64,
                            bytes: manifest.total_bytes,
                            batches: 0,
                        });
                    }
                    Err((reason, message)) => {
                        quarantine(&mut manifest, options, &root, &path, reason, message)
                    }
                }
            }
        }
        // Reverse so the stack pops subdirectories in sorted order.
        pending.extend(subdirectories.into_iter().rev());
    }
    if manifest.quarantined > 0 {
        manifest.warnings.push(TransferWarning::new(
            "media_quarantined",
            format!(
                "{} entries were skipped; see the quarantine report.",
                manifest.quarantined
            ),
        ));
    }
    Ok(manifest)
}

fn validate_options(options: MediaFolderOptions) -> Result<()> {
    if options.max_files == 0 || options.max_files > MAX_MEDIA_FOLDER_FILES {
        return Err(invalid(
            "max_files",
            format!("file limit must be in 1..={MAX_MEDIA_FOLDER_FILES}"),
        ));
    }
    if options.max_depth == 0 || options.max_depth > MAX_MEDIA_FOLDER_DEPTH {
        return Err(invalid(
            "max_depth",
            format!("depth must be in 1..={MAX_MEDIA_FOLDER_DEPTH}"),
        ));
    }
    if options.max_file_bytes == 0 || options.max_file_bytes > DEFAULT_MEDIA_BYTE_LIMIT as u64 {
        return Err(invalid(
            "max_file_bytes",
            format!("per-file limit must be in 1..={DEFAULT_MEDIA_BYTE_LIMIT}"),
        ));
    }
    if options.max_pixels == 0 || options.max_pixels > MAX_MEDIA_PIXELS {
        return Err(invalid(
            "max_pixels",
            format!("pixel budget must be in 1..={MAX_MEDIA_PIXELS}"),
        ));
    }
    if options.quarantine_detail_limit == 0
        || options.quarantine_detail_limit > DEFAULT_MEDIA_QUARANTINE_DETAILS
    {
        return Err(invalid(
            "quarantine_detail_limit",
            format!("quarantine details must be in 1..={DEFAULT_MEDIA_QUARANTINE_DETAILS}"),
        ));
    }
    Ok(())
}

fn quarantine(
    manifest: &mut MediaManifest,
    options: MediaFolderOptions,
    root: &Path,
    path: &Path,
    reason: MediaQuarantineReason,
    message: String,
) {
    manifest.quarantined += 1;
    if manifest.quarantine.len() < options.quarantine_detail_limit {
        manifest.quarantine.push(MediaQuarantineEntry {
            relative_path: path
                .strip_prefix(root)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/"),
            reason,
            message,
        });
    } else {
        manifest.quarantine_truncated = true;
    }
}

type Rejection = (MediaQuarantineReason, String);

fn inspect_file(
    root: &Path,
    path: &Path,
    options: MediaFolderOptions,
    hash_buf: &mut [u8],
    head: &mut Vec<u8>,
) -> std::result::Result<MediaManifestEntry, Rejection> {
    let relative = relative_path(root, path)?;
    let (_, mut file, length) = open_scoped(root, path, options.max_file_bytes)?;
    head.clear();
    let target_head = SNIFF_WINDOW_BYTES.min(length as usize);
    if head.capacity() < target_head {
        head.reserve(target_head - head.capacity());
    }
    let hash = hash_reader(&mut file, length, hash_buf, Some(head)).map_err(|error| {
        (
            MediaQuarantineReason::Unreadable,
            format!("read failed: {}", error.kind()),
        )
    })?;
    let detected = detect_media_type(head);
    let (mime, image, dimensions) = match detected {
        Some(detected) if detected.image.is_some() => {
            let dimensions = image_dimensions(&mut file, head, length, detected.image, options)
                .map_err(|error| (MediaQuarantineReason::CorruptImage, error.to_string()))?;
            (detected.mime, detected.image, dimensions)
        }
        Some(detected) => (detected.mime, None, None),
        None if options.include_unrecognized => ("application/octet-stream", None, None),
        None => {
            return Err((
                MediaQuarantineReason::UnrecognizedType,
                "the file signature is not a recognized media type".to_owned(),
            ));
        }
    };
    Ok(MediaManifestEntry {
        relative_path: relative,
        sha256: hash,
        mime: mime.to_owned(),
        image,
        byte_length: length,
        dimensions,
    })
}

/// Reads image dimensions and enforces the pixel budget. Usually the
/// in-memory head is enough; a JPEG whose frame header lies past it rewinds
/// the already-open file and seeks past skipped segments, and an animated GIF
/// or WebP larger than the head is read from the rewound file (bounded by the
/// per-file limit) so every frame counts toward the budget.
fn image_dimensions(
    file: &mut File,
    head: &[u8],
    length: u64,
    image: Option<MediaKind>,
    options: MediaFolderOptions,
) -> Result<Option<MediaDimensions>> {
    let whole = head.len() as u64 >= length;
    match image {
        Some(MediaKind::Jpeg) if !whole => {
            if let Ok(descriptor) =
                inspect_bytes_with_budget(head, DEFAULT_MEDIA_BYTE_LIMIT, options.max_pixels)
                && descriptor.dimensions.is_some()
            {
                return Ok(descriptor.dimensions);
            }
            file.seek(SeekFrom::Start(0))
                .map_err(|_| invalid("media", "the JPEG file could not be rewound"))?;
            let dimensions = jpeg_dimensions_from_seekable(file, length)?;
            if let Some(dimensions) = dimensions {
                enforce_frame_budget(dimensions, 1, options.max_pixels)?;
            }
            Ok(dimensions)
        }
        Some(MediaKind::Gif | MediaKind::WebP) if !whole => {
            file.seek(SeekFrom::Start(0))
                .map_err(|_| invalid("media", "the file could not be rewound"))?;
            let mut bytes = Vec::with_capacity(length as usize);
            file.take(length)
                .read_to_end(&mut bytes)
                .map_err(|_| invalid("media", "the file could not be read again"))?;
            Ok(
                inspect_bytes_with_budget(&bytes, DEFAULT_MEDIA_BYTE_LIMIT, options.max_pixels)?
                    .dimensions,
            )
        }
        _ => Ok(
            inspect_bytes_with_budget(head, DEFAULT_MEDIA_BYTE_LIMIT, options.max_pixels)?
                .dimensions,
        ),
    }
}

fn relative_path(root: &Path, path: &Path) -> std::result::Result<String, Rejection> {
    let relative = path.strip_prefix(root).map_err(|_| {
        (
            MediaQuarantineReason::OutsideRoot,
            "the entry is not under the approved root".to_owned(),
        )
    })?;
    let parts = relative
        .components()
        .map(|component| {
            component.as_os_str().to_str().ok_or((
                MediaQuarantineReason::NonUtf8Path,
                "the path is not valid UTF-8".to_owned(),
            ))
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(parts.join("/"))
}

/// Opens `path` only if it still resolves to a regular file under `root`
/// (guards against a directory being swapped for a symlink mid-walk).
fn open_scoped(
    root: &Path,
    path: &Path,
    max_bytes: u64,
) -> std::result::Result<(PathBuf, File, u64), Rejection> {
    let unreadable = |error: std::io::Error| {
        (
            MediaQuarantineReason::Unreadable,
            format!("open failed: {}", error.kind()),
        )
    };
    let resolved = fs::canonicalize(path).map_err(unreadable)?;
    if !resolved.starts_with(root) {
        return Err((
            MediaQuarantineReason::OutsideRoot,
            "the file resolves outside the approved root".to_owned(),
        ));
    }
    let file = File::open(&resolved).map_err(unreadable)?;
    let metadata = file.metadata().map_err(unreadable)?;
    if !metadata.is_file() {
        return Err((
            MediaQuarantineReason::SpecialFile,
            "not a regular file".to_owned(),
        ));
    }
    if metadata.len() > max_bytes {
        return Err((
            MediaQuarantineReason::TooLarge,
            format!(
                "{} bytes exceeds the {max_bytes}-byte limit",
                metadata.len()
            ),
        ));
    }
    Ok((resolved, file, metadata.len()))
}

/// Hashes at most `length` bytes (plus one, to notice growth) using the
/// caller-owned chunk `buffer`, keeping the first [`SNIFF_WINDOW_BYTES`] in
/// `head` when given.
fn hash_reader(
    file: &mut File,
    length: u64,
    buffer: &mut [u8],
    mut head: Option<&mut Vec<u8>>,
) -> std::io::Result<String> {
    let mut hasher = Sha256::new();
    let mut limited = file.take(length + 1);
    let mut total = 0_u64;
    loop {
        let read = limited.read(buffer)?;
        if read == 0 {
            break;
        }
        total += read as u64;
        hasher.update(&buffer[..read]);
        if let Some(head) = head.as_deref_mut() {
            let room = SNIFF_WINDOW_BYTES.saturating_sub(head.len());
            if room > 0 {
                head.extend_from_slice(&buffer[..read.min(room)]);
            }
        }
    }
    if total != length {
        return Err(std::io::Error::other("file size changed while reading"));
    }
    Ok(encode_hex(&hasher.finalize()))
}

/// Arrow schema of the rows [`MediaManifestBatches`] yields for `storage`.
pub fn media_manifest_schema(storage: MediaStorage) -> SchemaRef {
    let mut fields = vec![
        Field::new("path", DataType::Utf8, false),
        Field::new("sha256", DataType::Utf8, false),
        Field::new("mime", DataType::Utf8, false),
        Field::new("byte_length", DataType::UInt64, false),
        Field::new("width", DataType::UInt32, true),
        Field::new("height", DataType::UInt32, true),
    ];
    fields.push(match storage {
        MediaStorage::EmbeddedBytes => Field::new("bytes", DataType::LargeBinary, false),
        MediaStorage::UriReference => Field::new("uri", DataType::Utf8, false),
    });
    Arc::new(Schema::new(fields))
}

/// Streams a manifest as record batches. Each batch holds at most
/// `batch_rows` rows and, for embedded bytes, at most `max_batch_bytes` of
/// file content (a single file larger than that gets a batch of its own).
pub fn media_manifest_batches<'a>(
    manifest: &'a MediaManifest,
    storage: MediaStorage,
    batch_rows: usize,
    max_batch_bytes: u64,
    cancellation: &CancellationToken,
) -> Result<MediaManifestBatches<'a>> {
    if batch_rows == 0 || batch_rows > MAX_TRANSFER_BATCH_ROWS {
        return Err(invalid(
            "batch_rows",
            format!("batch rows must be in 1..={MAX_TRANSFER_BATCH_ROWS}"),
        ));
    }
    if max_batch_bytes == 0 {
        return Err(invalid(
            "max_batch_bytes",
            "batch byte budget must be positive",
        ));
    }
    Ok(MediaManifestBatches {
        manifest,
        storage,
        schema: media_manifest_schema(storage),
        batch_rows,
        max_batch_bytes,
        next: 0,
        cancellation: cancellation.clone(),
        failed: false,
        read_buf: Vec::new(),
    })
}

pub struct MediaManifestBatches<'a> {
    manifest: &'a MediaManifest,
    storage: MediaStorage,
    schema: SchemaRef,
    batch_rows: usize,
    max_batch_bytes: u64,
    next: usize,
    cancellation: CancellationToken,
    failed: bool,
    read_buf: Vec<u8>,
}

impl MediaManifestBatches<'_> {
    pub fn schema(&self) -> SchemaRef {
        self.schema.clone()
    }

    fn build(&mut self) -> Result<RecordBatch> {
        // Pre-compute the slice of entries for this batch so every Arrow builder
        // can be sized upfront with minimal reallocations.
        let start = self.next;
        let mut end = start;
        let mut batch_bytes = 0_u64;
        let mut path_bytes = 0_usize;
        let mut mime_bytes = 0_usize;
        while let Some(entry) = self.manifest.entries.get(end) {
            let count = end - start;
            if count == self.batch_rows
                || (count > 0
                    && self.storage == MediaStorage::EmbeddedBytes
                    && batch_bytes.saturating_add(entry.byte_length) > self.max_batch_bytes)
            {
                break;
            }
            if self.storage == MediaStorage::EmbeddedBytes {
                batch_bytes = batch_bytes.saturating_add(entry.byte_length);
            }
            path_bytes += entry.relative_path.len();
            mime_bytes += entry.mime.len();
            end += 1;
        }
        let rows = end - start;

        let mut paths = StringBuilder::with_capacity(rows, path_bytes);
        let mut hashes = StringBuilder::with_capacity(rows, rows * 64);
        let mut mimes = StringBuilder::with_capacity(rows, mime_bytes);
        let mut lengths = UInt64Builder::with_capacity(rows);
        let mut widths = UInt32Builder::with_capacity(rows);
        let mut heights = UInt32Builder::with_capacity(rows);
        let mut bytes = match self.storage {
            MediaStorage::EmbeddedBytes => Some(LargeBinaryBuilder::with_capacity(
                rows,
                usize::try_from(batch_bytes).unwrap_or(0),
            )),
            MediaStorage::UriReference => None,
        };
        let mut uris = match self.storage {
            MediaStorage::UriReference => {
                Some(StringBuilder::with_capacity(rows, path_bytes + rows * 32))
            }
            MediaStorage::EmbeddedBytes => None,
        };

        for entry in &self.manifest.entries[start..end] {
            if self.cancellation.is_cancelled() {
                return Err(LanceError::Cancelled);
            }
            match self.storage {
                MediaStorage::EmbeddedBytes => {
                    read_verified_into(&self.manifest.root, entry, &mut self.read_buf)?;
                    bytes
                        .as_mut()
                        .expect("embedded builder")
                        .append_value(&self.read_buf);
                }
                MediaStorage::UriReference => {
                    let uri = file_uri(&self.manifest.root, entry)?;
                    uris.as_mut().expect("uri builder").append_value(&uri);
                }
            }
            paths.append_value(&entry.relative_path);
            hashes.append_value(&entry.sha256);
            mimes.append_value(&entry.mime);
            lengths.append_value(entry.byte_length);
            widths.append_option(entry.dimensions.map(|dimensions| dimensions.width));
            heights.append_option(entry.dimensions.map(|dimensions| dimensions.height));
            self.next += 1;
        }
        let media: ArrayRef = match self.storage {
            MediaStorage::EmbeddedBytes => Arc::new(bytes.expect("embedded builder").finish()),
            MediaStorage::UriReference => Arc::new(uris.expect("uri builder").finish()),
        };
        RecordBatch::try_new(
            self.schema.clone(),
            vec![
                Arc::new(paths.finish()),
                Arc::new(hashes.finish()),
                Arc::new(mimes.finish()),
                Arc::new(lengths.finish()),
                Arc::new(widths.finish()),
                Arc::new(heights.finish()),
                media,
            ],
        )
        .map_err(arrow_error("build media manifest batch"))
    }
}

impl Iterator for MediaManifestBatches<'_> {
    type Item = Result<RecordBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed || self.next >= self.manifest.entries.len() {
            return None;
        }
        let batch = self.build();
        self.failed = batch.is_err();
        Some(batch)
    }
}

fn entry_path(root: &Path, entry: &MediaManifestEntry) -> PathBuf {
    entry
        .relative_path
        .split('/')
        .fold(root.to_path_buf(), |path, part| path.join(part))
}

/// Re-reads an entry into `buffer` for embedding, refusing it if it no longer
/// resolves under the root or its contents changed since the scan. Compares
/// raw 32-byte SHA-256 digests without allocating a hex string.
fn read_verified_into(root: &Path, entry: &MediaManifestEntry, buffer: &mut Vec<u8>) -> Result<()> {
    let path = entry_path(root, entry);
    let changed = || {
        invalid(
            "media",
            format!(
                "`{}` changed or moved since the scan; scan the folder again",
                entry.relative_path
            ),
        )
    };
    let expected_digest = decode_hex_32(&entry.sha256).ok_or_else(changed)?;
    let (resolved, file, length) =
        open_scoped(root, &path, entry.byte_length).map_err(|_| changed())?;
    if length != entry.byte_length {
        return Err(changed());
    }
    buffer.clear();
    let cap = length as usize;
    if buffer.capacity() < cap {
        buffer.reserve(cap - buffer.capacity());
    }
    file.take(length + 1)
        .read_to_end(buffer)
        .map_err(|source| io_error("read media file", resolved, source))?;
    if buffer.len() as u64 != length {
        return Err(changed());
    }
    let actual_digest: [u8; 32] = Sha256::digest(&*buffer).into();
    if actual_digest != expected_digest {
        return Err(changed());
    }
    Ok(())
}

fn file_uri(root: &Path, entry: &MediaManifestEntry) -> Result<String> {
    let path = entry_path(root, entry);
    let text = sdk_path(&path).ok_or_else(|| invalid("media", "path is not valid UTF-8"))?;
    Ok(path_to_file_uri(&text))
}

/// Formats a normalized local or Windows UNC path as an RFC 8089 `file://` URI
/// in a single allocation with percent-encoding for non-URI characters.
pub(super) fn path_to_file_uri(text: &str) -> String {
    const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";
    let bytes = text.as_bytes();
    let is_windows_drive = bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes.len() == 2 || bytes[2] == b'\\' || bytes[2] == b'/');
    let is_unc = bytes.len() >= 2
        && ((bytes[0] == b'/' && bytes[1] == b'/') || (bytes[0] == b'\\' && bytes[1] == b'\\'));
    let normalize_backslash =
        is_windows_drive || is_unc || (cfg!(windows) && !bytes.starts_with(b"/"));
    let starts_with_sep = bytes
        .first()
        .is_some_and(|&b| b == b'/' || (normalize_backslash && b == b'\\'));

    let mut uri = String::with_capacity(text.len() + 16);
    if is_unc {
        // `\\server\share\file` -> `file://server/share/file`
        uri.push_str("file:");
    } else if starts_with_sep {
        // `/path/to/file` -> `file:///path/to/file`
        uri.push_str("file://");
    } else {
        // `C:\path\to\file` -> `file:///C:/path/to/file`
        uri.push_str("file:///");
    }
    for &raw_byte in bytes {
        let byte = if normalize_backslash && raw_byte == b'\\' {
            b'/'
        } else {
            raw_byte
        };
        if byte.is_ascii_alphanumeric() || b"-._~/:".contains(&byte) {
            uri.push(byte as char);
        } else {
            uri.push('%');
            uri.push(HEX_UPPER[(byte >> 4) as usize] as char);
            uri.push(HEX_UPPER[(byte & 0x0f) as usize] as char);
        }
    }
    uri
}

#[cfg(test)]
mod tests {
    use super::path_to_file_uri;

    #[test]
    fn file_uri_handles_posix_windows_drive_and_unc_paths() {
        assert_eq!(
            path_to_file_uri("/tmp/my photos/a#1.png"),
            "file:///tmp/my%20photos/a%231.png"
        );
        assert_eq!(
            path_to_file_uri(r"/tmp/my photos/a\b.png"),
            "file:///tmp/my%20photos/a%5Cb.png"
        );
        assert_eq!(
            path_to_file_uri(r"C:\Users\me\my photos\a.png"),
            "file:///C:/Users/me/my%20photos/a.png"
        );
        assert_eq!(
            path_to_file_uri(r"\\fileserver\media share\cat photo.jpg"),
            "file://fileserver/media%20share/cat%20photo.jpg"
        );
        assert_eq!(
            path_to_file_uri("//fileserver/share/img.png"),
            "file://fileserver/share/img.png"
        );
    }
}
