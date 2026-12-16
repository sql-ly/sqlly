#![cfg(not(target_arch = "wasm32"))]
#![forbid(unsafe_code)]

use std::fs;
use std::path::Path;

use arrow_array::{Array, LargeBinaryArray, StringArray, UInt32Array};
use sha2::{Digest, Sha256};
use sqlly_lance::media::MediaKind;
use sqlly_lance::*;

fn png(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
    bytes
}

fn webp_lossy(width: u16, height: u16) -> Vec<u8> {
    let mut bytes = b"RIFF\0\0\0\0WEBPVP8 \x0a\0\0\0".to_vec();
    bytes.extend_from_slice(&[0x00, 0x00, 0x00, 0x9d, 0x01, 0x2a]);
    bytes.extend_from_slice(&width.to_le_bytes());
    bytes.extend_from_slice(&height.to_le_bytes());
    bytes
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// a.png, docs/manual.pdf, docs/notes.txt, photos/b.webp, photos/broken.png,
/// photos/bomb.png, photos/deep/c.png
fn media_tree(root: &Path) {
    fs::create_dir_all(root.join("docs")).unwrap();
    fs::create_dir_all(root.join("photos/deep")).unwrap();
    fs::write(root.join("a.png"), png(4, 3)).unwrap();
    fs::write(root.join("docs/manual.pdf"), b"%PDF-1.7\n...").unwrap();
    fs::write(root.join("docs/notes.txt"), b"plain text").unwrap();
    fs::write(root.join("photos/b.webp"), webp_lossy(32, 16)).unwrap();
    fs::write(root.join("photos/broken.png"), b"\x89PNG\r\n\x1a\n\0\0").unwrap();
    fs::write(root.join("photos/bomb.png"), png(100_000, 100_000)).unwrap();
    fs::write(root.join("photos/deep/c.png"), png(1, 1)).unwrap();
}

fn scan(root: &Path, options: MediaFolderOptions) -> MediaManifest {
    scan_media_folder(root, options, &CancellationToken::new(), |_| {}).unwrap()
}

fn paths(manifest: &MediaManifest) -> Vec<&str> {
    manifest
        .entries
        .iter()
        .map(|entry| entry.relative_path.as_str())
        .collect()
}

fn quarantined(manifest: &MediaManifest) -> Vec<(&str, MediaQuarantineReason)> {
    manifest
        .quarantine
        .iter()
        .map(|entry| (entry.relative_path.as_str(), entry.reason))
        .collect()
}

#[test]
fn manifest_lists_hash_mime_size_and_dimensions_and_quarantines_the_rest() {
    let temp = tempfile::tempdir().unwrap();
    media_tree(temp.path());
    let manifest = scan(temp.path(), MediaFolderOptions::default());
    assert_eq!(manifest.status, MediaScanStatus::Completed);
    assert_eq!(
        paths(&manifest),
        vec![
            "a.png",
            "docs/manual.pdf",
            "photos/b.webp",
            "photos/deep/c.png"
        ]
    );
    let png_entry = &manifest.entries[0];
    assert_eq!(png_entry.mime, "image/png");
    assert_eq!(png_entry.image, Some(MediaKind::Png));
    assert_eq!(png_entry.byte_length, png(4, 3).len() as u64);
    assert_eq!(png_entry.sha256, sha256(&png(4, 3)));
    assert_eq!(png_entry.dimensions.unwrap().width, 4);
    let pdf = &manifest.entries[1];
    assert_eq!(pdf.mime, "application/pdf");
    assert_eq!(pdf.image, None);
    assert_eq!(pdf.dimensions, None);
    let webp = &manifest.entries[2];
    assert_eq!(webp.mime, "image/webp");
    assert_eq!(webp.dimensions.unwrap().height, 16);
    assert_eq!(
        manifest.total_bytes,
        manifest
            .entries
            .iter()
            .map(|entry| entry.byte_length)
            .sum::<u64>()
    );

    assert_eq!(
        quarantined(&manifest),
        vec![
            ("docs/notes.txt", MediaQuarantineReason::UnrecognizedType),
            ("photos/bomb.png", MediaQuarantineReason::CorruptImage),
            ("photos/broken.png", MediaQuarantineReason::CorruptImage),
        ]
    );
    assert!(manifest.quarantine[1].message.contains("pixel limit"));
    assert_eq!(manifest.quarantined, 3);
    assert!(
        manifest
            .warnings
            .iter()
            .any(|warning| warning.code == "media_quarantined")
    );
}

#[test]
fn limits_are_explicit_and_bounded() {
    let temp = tempfile::tempdir().unwrap();
    media_tree(temp.path());

    let unrecognized = scan(
        temp.path(),
        MediaFolderOptions {
            include_unrecognized: true,
            ..Default::default()
        },
    );
    let notes = unrecognized
        .entries
        .iter()
        .find(|entry| entry.relative_path == "docs/notes.txt")
        .unwrap();
    assert_eq!(notes.mime, "application/octet-stream");

    let shallow = scan(
        temp.path(),
        MediaFolderOptions {
            max_depth: 1,
            ..Default::default()
        },
    );
    assert!(!paths(&shallow).contains(&"photos/deep/c.png"));
    assert!(quarantined(&shallow).contains(&("photos/deep", MediaQuarantineReason::DepthLimit)));

    let few = scan(
        temp.path(),
        MediaFolderOptions {
            max_files: 2,
            ..Default::default()
        },
    );
    assert_eq!(few.status, MediaScanStatus::FileLimitReached);
    assert_eq!(few.entries.len(), 2);

    let small = scan(
        temp.path(),
        MediaFolderOptions {
            max_file_bytes: 10,
            ..Default::default()
        },
    );
    assert!(quarantined(&small).contains(&("a.png", MediaQuarantineReason::TooLarge)));

    let terse = scan(
        temp.path(),
        MediaFolderOptions {
            quarantine_detail_limit: 1,
            ..Default::default()
        },
    );
    assert_eq!(terse.quarantine.len(), 1);
    assert_eq!(terse.quarantined, 3);
    assert!(terse.quarantine_truncated);

    for invalid in [
        MediaFolderOptions {
            max_files: 0,
            ..Default::default()
        },
        MediaFolderOptions {
            max_depth: MAX_MEDIA_FOLDER_DEPTH + 1,
            ..Default::default()
        },
        MediaFolderOptions {
            max_pixels: 0,
            ..Default::default()
        },
        MediaFolderOptions {
            max_file_bytes: 0,
            ..Default::default()
        },
    ] {
        assert!(
            scan_media_folder(temp.path(), invalid, &CancellationToken::new(), |_| {}).is_err()
        );
    }

    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let cancelled = scan_media_folder(
        temp.path(),
        MediaFolderOptions::default(),
        &cancellation,
        |_| {},
    )
    .unwrap();
    assert_eq!(cancelled.status, MediaScanStatus::Cancelled);
    assert!(cancelled.entries.is_empty());
    assert!(
        scan_media_folder(
            temp.path().join("missing"),
            MediaFolderOptions::default(),
            &CancellationToken::new(),
            |_| {}
        )
        .is_err()
    );
}

#[cfg(unix)]
#[test]
fn symlinks_are_never_followed() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("secret.png"), png(2, 2)).unwrap();
    fs::create_dir(outside.path().join("dir")).unwrap();
    fs::write(outside.path().join("dir/inner.png"), png(2, 2)).unwrap();
    fs::write(root.path().join("inside.png"), png(1, 1)).unwrap();
    std::os::unix::fs::symlink(
        outside.path().join("secret.png"),
        root.path().join("file-link.png"),
    )
    .unwrap();
    std::os::unix::fs::symlink(outside.path().join("dir"), root.path().join("dir-link")).unwrap();
    std::os::unix::fs::symlink(
        root.path().join("inside.png"),
        root.path().join("inner-link.png"),
    )
    .unwrap();
    let manifest = scan(root.path(), MediaFolderOptions::default());
    assert_eq!(paths(&manifest), vec!["inside.png"]);
    assert_eq!(
        quarantined(&manifest),
        vec![
            ("dir-link", MediaQuarantineReason::SymlinkNotFollowed),
            ("file-link.png", MediaQuarantineReason::SymlinkNotFollowed),
            ("inner-link.png", MediaQuarantineReason::SymlinkNotFollowed),
        ]
    );
}

#[test]
fn manifest_batches_embed_bytes_or_reference_uris() {
    let temp = tempfile::tempdir().unwrap();
    media_tree(temp.path());
    let manifest = scan(temp.path(), MediaFolderOptions::default());

    let embedded = media_manifest_batches(
        &manifest,
        MediaStorage::EmbeddedBytes,
        10,
        DEFAULT_MEDIA_BATCH_BYTES,
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(
        embedded.schema(),
        media_manifest_schema(MediaStorage::EmbeddedBytes)
    );
    let batches = embedded.collect::<Result<Vec<_>>>().unwrap();
    assert_eq!(batches.len(), 1);
    let batch = &batches[0];
    assert_eq!(batch.num_rows(), 4);
    let bytes = batch
        .column_by_name("bytes")
        .unwrap()
        .as_any()
        .downcast_ref::<LargeBinaryArray>()
        .unwrap();
    assert_eq!(bytes.value(0), png(4, 3).as_slice());
    assert_eq!(bytes.value(1), b"%PDF-1.7\n...");
    let widths = batch
        .column_by_name("width")
        .unwrap()
        .as_any()
        .downcast_ref::<UInt32Array>()
        .unwrap();
    assert_eq!(widths.value(0), 4);
    assert!(widths.is_null(1));
    assert!(batch.column_by_name("uri").is_none());

    // A small byte budget splits batches, but never below one file each.
    let split = media_manifest_batches(
        &manifest,
        MediaStorage::EmbeddedBytes,
        10,
        30,
        &CancellationToken::new(),
    )
    .unwrap()
    .collect::<Result<Vec<_>>>()
    .unwrap();
    assert_eq!(split.iter().map(|batch| batch.num_rows()).sum::<usize>(), 4);
    assert!(split.len() >= 3);

    let referenced = media_manifest_batches(
        &manifest,
        MediaStorage::UriReference,
        3,
        1,
        &CancellationToken::new(),
    )
    .unwrap()
    .collect::<Result<Vec<_>>>()
    .unwrap();
    assert_eq!(
        referenced
            .iter()
            .map(|batch| batch.num_rows())
            .collect::<Vec<_>>(),
        vec![3, 1]
    );
    let uris = referenced[0]
        .column_by_name("uri")
        .unwrap()
        .as_any()
        .downcast_ref::<StringArray>()
        .unwrap();
    assert!(uris.value(0).starts_with("file:///"), "{}", uris.value(0));
    assert!(uris.value(0).ends_with("/a.png"));
    assert!(uris.value(2).ends_with("/photos/b.webp"));
    assert!(referenced[0].column_by_name("bytes").is_none());

    assert!(
        media_manifest_batches(
            &manifest,
            MediaStorage::UriReference,
            0,
            1,
            &CancellationToken::new()
        )
        .is_err()
    );
}

#[test]
fn files_changed_after_the_scan_are_refused_when_embedding() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join("a.png"), png(4, 3)).unwrap();
    let manifest = scan(temp.path(), MediaFolderOptions::default());
    fs::write(temp.path().join("a.png"), png(4, 4)).unwrap();
    let mut batches = media_manifest_batches(
        &manifest,
        MediaStorage::EmbeddedBytes,
        10,
        DEFAULT_MEDIA_BATCH_BYTES,
        &CancellationToken::new(),
    )
    .unwrap();
    let error = batches.next().unwrap().unwrap_err();
    assert!(error.to_string().contains("changed or moved"), "{error}");
    assert!(batches.next().is_none());
}

#[test]
fn uris_percent_encode_unsafe_characters() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join("my photo #1 ü.png"), png(1, 1)).unwrap();
    let manifest = scan(temp.path(), MediaFolderOptions::default());
    let batch = media_manifest_batches(
        &manifest,
        MediaStorage::UriReference,
        10,
        1,
        &CancellationToken::new(),
    )
    .unwrap()
    .next()
    .unwrap()
    .unwrap();
    let uri = batch
        .column_by_name("uri")
        .unwrap()
        .as_any()
        .downcast_ref::<StringArray>()
        .unwrap()
        .value(0)
        .to_owned();
    assert!(uri.ends_with("/my%20photo%20%231%20%C3%BC.png"), "{uri}");
    let path = batch
        .column_by_name("path")
        .unwrap()
        .as_any()
        .downcast_ref::<StringArray>()
        .unwrap()
        .value(0)
        .to_owned();
    assert_eq!(path, "my photo #1 ü.png");
}

fn jpeg_with_late_frame_header(prefix: usize, width: u16, height: u16) -> Vec<u8> {
    let mut bytes = vec![0xff, 0xd8];
    while bytes.len() < prefix {
        bytes.extend_from_slice(&[0xff, 0xe1, 0xff, 0xff]);
        bytes.extend(std::iter::repeat_n(0_u8, 0xffff - 2));
    }
    bytes.extend_from_slice(&[0xff, 0xc0, 0x00, 0x11, 0x08]);
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.extend_from_slice(&[0x03, 0x01, 0x11, 0x00, 0x02, 0x11, 0x01, 0x03, 0x11, 0x01]);
    bytes.extend_from_slice(&[0xff, 0xd9]);
    bytes
}

fn animated_gif(width: u16, height: u16, frames: usize, padding: usize) -> Vec<u8> {
    let mut bytes = b"GIF89a".to_vec();
    bytes.extend_from_slice(&width.to_le_bytes());
    bytes.extend_from_slice(&height.to_le_bytes());
    bytes.extend_from_slice(&[0x00, 0x00, 0x00]);
    // A comment extension pushes the frames past the in-memory head.
    bytes.extend_from_slice(&[0x21, 0xfe]);
    for _ in 0..padding / 255 {
        bytes.push(255);
        bytes.extend(std::iter::repeat_n(b'x', 255));
    }
    bytes.push(0);
    for _ in 0..frames {
        bytes.push(0x2c);
        bytes.extend_from_slice(&[0, 0, 0, 0]);
        bytes.extend_from_slice(&width.to_le_bytes());
        bytes.extend_from_slice(&height.to_le_bytes());
        bytes.extend_from_slice(&[0x00, 0x02, 0x01, 0x00, 0x00]);
    }
    bytes.push(0x3b);
    bytes
}

#[test]
fn large_jpegs_and_animations_are_sized_past_the_sniff_window() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(
        temp.path().join("late.jpg"),
        jpeg_with_late_frame_header(300 * 1024, 640, 480),
    )
    .unwrap();
    fs::write(
        temp.path().join("bomb.gif"),
        animated_gif(1_000, 1_000, 101, 300 * 1024),
    )
    .unwrap();
    fs::write(
        temp.path().join("ok.gif"),
        animated_gif(1_000, 1_000, 5, 300 * 1024),
    )
    .unwrap();
    let manifest = scan(temp.path(), MediaFolderOptions::default());
    assert_eq!(paths(&manifest), vec!["late.jpg", "ok.gif"]);
    let jpeg = &manifest.entries[0];
    assert_eq!(jpeg.mime, "image/jpeg");
    assert_eq!(jpeg.dimensions.unwrap().width, 640);
    assert_eq!(
        quarantined(&manifest),
        vec![("bomb.gif", MediaQuarantineReason::CorruptImage)]
    );
    assert!(manifest.quarantine[0].message.contains("animation frames"));
}
